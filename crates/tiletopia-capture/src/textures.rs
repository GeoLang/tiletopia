use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use image::{GenericImage, GenericImageView, ImageFormat, RgbImage};
use rayon::prelude::*;
use tiletopia_core::tiling_progress::{TilingProgress, TilingSteps};

use crate::CaptureError;
use crate::jpeg::{self, JpegFailure};
use crate::records::{MappedRecords, RecordFile, RecordWriter, map_file};
use crate::source::SourceMaterial;

const BLOCK_SIDE: u32 = 512;
const BLOCK_JPEG_QUALITY: i32 = 95;
// 13 MB of 512 by 512 RGB blocks
const BLOCKS_IN_MEMORY_PER_WORKER: usize = 16;
const MOST_TEXTURE_SIDE: u32 = 32_768;
// a whole decode of a format with no band reader
const MOST_WHOLE_DECODE_BYTES: u64 = 256 * 1024 * 1024;
// two workers decode a texture of 8192 by 8192 at once
const DECODE_BYTES_PER_WORKER: u64 = 80 * 1024 * 1024;
const DECODE_BYTES_BESIDE_WORKERS: u64 = 64 * 1024 * 1024;
const PNG_BAND_ROWS: u32 = BLOCK_SIDE;

struct DecodeMemory {
    total_bytes: u64,
    free_bytes: Mutex<u64>,
    freed: Condvar,
}

struct DecodeShare<'a> {
    memory: &'a DecodeMemory,
    bytes: u64,
}

impl DecodeMemory {
    fn new(total_bytes: u64) -> Self {
        Self {
            total_bytes,
            free_bytes: Mutex::new(total_bytes),
            freed: Condvar::new(),
        }
    }

    fn take(&self, bytes: u64) -> DecodeShare<'_> {
        let bytes = bytes.min(self.total_bytes);
        let free = self
            .free_bytes
            .lock()
            .expect("no thread panics with the lock");
        let mut free = self
            .freed
            .wait_while(free, |free| *free < bytes)
            .expect("no thread panics with the lock");
        *free -= bytes;
        DecodeShare {
            memory: self,
            bytes,
        }
    }
}

impl Drop for DecodeShare<'_> {
    fn drop(&mut self) {
        if let Ok(mut free) = self.memory.free_bytes.lock() {
            *free += self.bytes;
        }
        self.memory.freed.notify_all();
    }
}

struct StoredBlock {
    offset: usize,
    length: usize,
}

struct StoredTexture {
    width: u32,
    height: u32,
    blocks: Vec<StoredBlock>,
}

struct CachedBlock {
    pixels: Arc<RgbImage>,
    last_use: u64,
}

#[derive(Default)]
struct BlockCache {
    blocks: HashMap<(u32, u32), CachedBlock>,
    uses: u64,
}

pub struct TextureStore {
    textures: Vec<StoredTexture>,
    blocks: MappedRecords<u8>,
    // removes the mapped file once the mapping above is gone
    _block_file: RecordFile<u8>,
    cache: Mutex<BlockCache>,
    most_blocks_in_memory: usize,
}

#[derive(Clone)]
pub struct Tint {
    pub channels: [[u8; 256]; 3],
}

#[derive(Clone)]
pub struct Material {
    pub color: [u8; 3],
    pub texture: Option<u32>,
    pub tint: Option<Box<Tint>>,
}

fn linear_to_srgb(linear: f32) -> f32 {
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_to_linear(srgb: f32) -> f32 {
    if srgb <= 0.040_45 {
        srgb / 12.92
    } else {
        ((srgb + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_byte(linear: f32) -> u8 {
    (linear_to_srgb(linear.clamp(0.0, 1.0)) * 255.0).round() as u8
}

impl Material {
    fn new(source: &SourceMaterial, texture: Option<u32>) -> Self {
        let is_tinted = source.linear_color.iter().any(|&value| value != 1.0);
        let tint = (texture.is_some() && is_tinted).then(|| {
            Box::new(Tint {
                channels: source.linear_color.map(|factor| {
                    std::array::from_fn(|value| {
                        srgb_byte(srgb_to_linear(value as f32 / 255.0) * factor)
                    })
                }),
            })
        });
        Self {
            color: source.linear_color.map(srgb_byte),
            texture,
            tint,
        }
    }
}

fn write_band(
    band: &RgbImage,
    writer: &Mutex<RecordWriter<u8>>,
    blocks: &mut Vec<StoredBlock>,
) -> Result<(), CaptureError> {
    let mut encoded: Vec<Vec<u8>> = Vec::new();
    for y in (0..band.height()).step_by(BLOCK_SIDE as usize) {
        for x in (0..band.width()).step_by(BLOCK_SIDE as usize) {
            let width = BLOCK_SIDE.min(band.width() - x);
            let height = BLOCK_SIDE.min(band.height() - y);
            let block = band.view(x, y, width, height).to_image();
            encoded.push(jpeg::encode(
                &block,
                BLOCK_JPEG_QUALITY,
                turbojpeg::Subsamp::None,
            ));
        }
    }
    let mut writer = writer.lock().expect("no thread panics with the lock");
    for block in encoded {
        blocks.push(StoredBlock {
            offset: writer.count() as usize,
            length: block.len(),
        });
        writer.extend(&block)?;
    }
    Ok(())
}

enum TextureFailure {
    Undecodable(String),
    Job(CaptureError),
}

impl From<CaptureError> for TextureFailure {
    fn from(error: CaptureError) -> Self {
        Self::Job(error)
    }
}

impl From<JpegFailure> for TextureFailure {
    fn from(failure: JpegFailure) -> Self {
        match failure {
            JpegFailure::Undecodable(reason) => Self::Undecodable(reason),
            JpegFailure::Job(error) => Self::Job(error),
        }
    }
}

fn undecodable(error: impl std::fmt::Display) -> TextureFailure {
    TextureFailure::Undecodable(error.to_string())
}

fn for_each_png_band(
    path: &Path,
    mut on_band: impl FnMut(RgbImage) -> Result<(), CaptureError>,
) -> Result<bool, TextureFailure> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path).map_err(undecodable)?));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(undecodable)?;
    if reader.info().interlaced {
        return Ok(false);
    }
    let (width, height) = (reader.info().width, reader.info().height);
    let samples = reader.output_color_type().0.samples();
    let mut row = 0;
    while row < height {
        let rows = PNG_BAND_ROWS.min(height - row);
        let mut band = Vec::with_capacity(width as usize * rows as usize * 3);
        for _ in 0..rows {
            let decoded = reader
                .next_row()
                .map_err(undecodable)?
                .ok_or_else(|| undecodable("it ends before its last row"))?;
            for pixel in decoded.data().chunks_exact(samples) {
                let [red, green, blue] = match samples {
                    1 | 2 => [pixel[0]; 3],
                    _ => [pixel[0], pixel[1], pixel[2]],
                };
                band.extend_from_slice(&[red, green, blue]);
            }
        }
        on_band(RgbImage::from_raw(width, rows, band).expect("a full band of rows"))?;
        row += rows;
    }
    Ok(true)
}

fn store_texture(
    path: &Path,
    writer: &Mutex<RecordWriter<u8>>,
    decode_memory: &DecodeMemory,
    steps: &TilingSteps<'_>,
) -> Result<StoredTexture, TextureFailure> {
    let reader = image::ImageReader::open(path)
        .and_then(image::ImageReader::with_guessed_format)
        .map_err(undecodable)?;
    let format = reader.format();
    let (width, height) = reader.into_dimensions().map_err(undecodable)?;
    if width.max(height) > MOST_TEXTURE_SIDE || width.min(height) == 0 {
        return Err(TextureFailure::Job(CaptureError::Input(format!(
            "it is {width}x{height} pixels, and a side has at most {MOST_TEXTURE_SIDE}"
        ))));
    }
    let bytes_per_block_row = u64::from(width) * 3 * u64::from(BLOCK_SIDE);
    let mut blocks = Vec::new();
    let is_stored = match format {
        Some(ImageFormat::Jpeg) => {
            let jpeg = map_file(path).map_err(undecodable)?;
            let share =
                decode_memory.take(bytes_per_block_row * u64::from(height.div_ceil(BLOCK_SIDE)));
            // libjpeg-turbo decodes from the first row again for every band
            let block_rows = (share.bytes / bytes_per_block_row).max(1) as u32;
            jpeg::for_each_band(&jpeg, block_rows * BLOCK_SIDE, |band| {
                steps.finish(0)?;
                write_band(&band, writer, &mut blocks)
            })?;
            true
        }
        Some(ImageFormat::Png) => {
            let _share = decode_memory.take(bytes_per_block_row);
            for_each_png_band(path, |band| {
                steps.finish(0)?;
                write_band(&band, writer, &mut blocks)
            })?
        }
        _ => false,
    };
    if !is_stored {
        let _share = decode_memory.take(MOST_WHOLE_DECODE_BYTES);
        let mut reader = image::ImageReader::open(path)
            .and_then(image::ImageReader::with_guessed_format)
            .map_err(undecodable)?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MOST_WHOLE_DECODE_BYTES);
        reader.limits(limits);
        let image = reader.decode().map_err(undecodable)?.into_rgb8();
        for row in (0..height).step_by(BLOCK_SIDE as usize) {
            let rows = BLOCK_SIDE.min(height - row);
            let band = image.view(0, row, width, rows).to_image();
            write_band(&band, writer, &mut blocks)?;
        }
    }
    Ok(StoredTexture {
        width,
        height,
        blocks,
    })
}

#[derive(Clone, Copy, Debug)]
pub struct TextureRegion {
    pub texture: u32,
    pub left: i64,
    pub top: i64,
    pub width: u32,
    pub height: u32,
    pub repeats: bool,
}

impl TextureStore {
    pub fn build(
        scratch_dir: &Path,
        source_materials: &[SourceMaterial],
        workers: usize,
        progress: &TilingProgress<'_>,
    ) -> Result<(Self, Vec<Material>), CaptureError> {
        let writer = Mutex::new(RecordWriter::create(scratch_dir.join("texture-blocks"))?);
        let decode_memory = DecodeMemory::new(
            workers as u64 * DECODE_BYTES_PER_WORKER + DECODE_BYTES_BESIDE_WORKERS,
        );
        let mut index_of_path: HashMap<&PathBuf, usize> = HashMap::new();
        let mut paths: Vec<&PathBuf> = Vec::new();
        for path in source_materials
            .iter()
            .filter_map(|source| source.texture_path.as_ref())
        {
            index_of_path.entry(path).or_insert_with(|| {
                paths.push(path);
                paths.len() - 1
            });
        }
        let steps = progress.steps(paths.len());
        let stored: Vec<Option<StoredTexture>> = paths
            .par_iter()
            .with_max_len(1)
            .map(|path| {
                let name = path.file_name().unwrap_or_default().display();
                let stored = match store_texture(path, &writer, &decode_memory, &steps) {
                    Ok(stored) => Some(stored),
                    Err(TextureFailure::Undecodable(reason)) => {
                        tracing::warn!(
                            "texture {name} undecodable, its faces stay untextured: {reason}"
                        );
                        None
                    }
                    Err(TextureFailure::Job(CaptureError::Input(reason))) => {
                        return Err(CaptureError::Input(format!("texture {name}: {reason}")));
                    }
                    Err(TextureFailure::Job(error)) => return Err(error),
                };
                steps.finish(1)?;
                Ok(stored)
            })
            .collect::<Result<_, CaptureError>>()?;
        let mut textures = Vec::new();
        let texture_of_path: Vec<Option<u32>> = stored
            .into_iter()
            .map(|stored| {
                textures.push(stored?);
                Some((textures.len() - 1) as u32)
            })
            .collect();
        let materials = source_materials
            .iter()
            .map(|source| {
                let path = source.texture_path.as_ref();
                Material::new(
                    source,
                    path.and_then(|path| texture_of_path[index_of_path[path]]),
                )
            })
            .collect();
        let writer = writer.into_inner().expect("no thread panics with the lock");
        let block_file = writer.finish()?;
        Ok((
            Self {
                textures,
                blocks: block_file.map()?,
                _block_file: block_file,
                cache: Mutex::default(),
                most_blocks_in_memory: workers * BLOCKS_IN_MEMORY_PER_WORKER,
            },
            materials,
        ))
    }

    pub fn texture_count(&self) -> usize {
        self.textures.len()
    }

    pub fn dimensions(&self, texture: u32) -> [u32; 2] {
        let texture = &self.textures[texture as usize];
        [texture.width, texture.height]
    }

    fn block(&self, texture: u32, index: u32) -> Arc<RgbImage> {
        {
            let mut cache = self.cache.lock().expect("no thread panics with the lock");
            cache.uses += 1;
            let last_use = cache.uses;
            if let Some(cached) = cache.blocks.get_mut(&(texture, index)) {
                cached.last_use = last_use;
                return Arc::clone(&cached.pixels);
            }
        }
        let stored = &self.textures[texture as usize].blocks[index as usize];
        let encoded = &self.blocks[stored.offset..stored.offset + stored.length];
        let pixels = Arc::new(jpeg::decode(encoded));

        let mut cache = self.cache.lock().expect("no thread panics with the lock");
        if cache.blocks.len() >= self.most_blocks_in_memory {
            let oldest = cache
                .blocks
                .iter()
                .min_by_key(|(_, cached)| cached.last_use)
                .map(|(&key, _)| key);
            if let Some(oldest) = oldest {
                cache.blocks.remove(&oldest);
            }
        }
        let last_use = cache.uses;
        cache.blocks.insert(
            (texture, index),
            CachedBlock {
                pixels: Arc::clone(&pixels),
                last_use,
            },
        );
        pixels
    }

    pub fn paint(
        &self,
        region: TextureRegion,
        tint: Option<&Tint>,
        target: &mut RgbImage,
        [target_left, target_top, target_width, target_height]: [u32; 4],
    ) {
        // a band of target rows sums the source rows under it, so a wide region never sits in memory at full size
        const TARGET_ROWS_AT_ONCE: u32 = 64;
        // a texture that repeats over a floor has far more source texels than the atlas has room for
        const SOURCE_TEXELS_AVERAGED_PER_SIDE: u32 = 4;
        let step_of = |source_size: u32, target_size: u32| {
            (source_size / target_size / SOURCE_TEXELS_AVERAGED_PER_SIDE).max(1)
        };
        let row_step = step_of(region.height, target_height);
        let column_step = step_of(region.width, target_width);
        let [texture_width, texture_height] = self.dimensions(region.texture);
        let blocks_across = texture_width.div_ceil(BLOCK_SIDE);
        let within = |value: i64, size: u32| -> u32 {
            if region.repeats {
                value.rem_euclid(i64::from(size)) as u32
            } else {
                value.clamp(0, i64::from(size) - 1) as u32
            }
        };
        let target_of = |source: u32, source_size: u32, target_size: u32| -> u32 {
            (u64::from(source) * u64::from(target_size) / u64::from(source_size)) as u32
        };
        let first_source_of = |target: u32, source_size: u32, target_size: u32| -> u32 {
            (u64::from(target) * u64::from(source_size)).div_ceil(u64::from(target_size)) as u32
        };

        for band_top in (0..target_height).step_by(TARGET_ROWS_AT_ONCE as usize) {
            let band_rows = TARGET_ROWS_AT_ONCE.min(target_height - band_top);
            let mut sums = vec![[0u32; 4]; (target_width * band_rows) as usize];
            let source_rows = first_source_of(band_top, region.height, target_height)
                ..first_source_of(band_top + band_rows, region.height, target_height);
            for source_row in source_rows.step_by(row_step as usize) {
                let y = within(region.top + i64::from(source_row), texture_height);
                let target_row = target_of(source_row, region.height, target_height) - band_top;
                let row_start = (target_row * target_width) as usize;
                let mut column = 0;
                let mut held: Option<(u32, Arc<RgbImage>)> = None;
                while column < region.width {
                    let x = within(region.left + i64::from(column), texture_width);
                    let block_index = y / BLOCK_SIDE * blocks_across + x / BLOCK_SIDE;
                    let block = match held.take() {
                        Some((index, block)) if index == block_index => block,
                        _ => self.block(region.texture, block_index),
                    };
                    let is_inside = (0..i64::from(texture_width))
                        .contains(&(region.left + i64::from(column)))
                        || region.repeats;
                    let run = if is_inside && column_step == 1 {
                        (block.width() - x % BLOCK_SIDE).min(region.width - column)
                    } else {
                        1
                    };
                    let block_row = (y % BLOCK_SIDE * block.width() + x % BLOCK_SIDE) as usize * 3;
                    let pixels = &block.as_raw()[block_row..block_row + run as usize * 3];
                    for (offset, pixel) in pixels.as_chunks::<3>().0.iter().enumerate() {
                        let target_column =
                            target_of(column + offset as u32, region.width, target_width);
                        let sum = &mut sums[row_start + target_column as usize];
                        for channel in 0..3 {
                            sum[channel] += u32::from(pixel[channel]);
                        }
                        sum[3] += 1;
                    }
                    column += run.max(column_step);
                    held = Some((block_index, block));
                }
            }
            for row in 0..band_rows {
                for column in 0..target_width {
                    let [red, green, blue, count] = sums[(row * target_width + column) as usize];
                    let mut color = [red, green, blue].map(|sum| ((sum + count / 2) / count) as u8);
                    if let Some(tint) = tint {
                        for (value, channel) in color.iter_mut().zip(&tint.channels) {
                            *value = channel[*value as usize];
                        }
                    }
                    target.put_pixel(
                        target_left + column,
                        target_top + band_top + row,
                        image::Rgb(color),
                    );
                }
            }
        }
    }
}

pub fn fill_rect(target: &mut RgbImage, [left, top, width, height]: [u32; 4], color: [u8; 3]) {
    let mut area = target.sub_image(left, top, width, height);
    for y in 0..height {
        for x in 0..width {
            area.put_pixel(x, y, image::Rgb(color));
        }
    }
}
