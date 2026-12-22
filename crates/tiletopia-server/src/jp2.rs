use std::fs::File;
use std::ops::Range;
use std::path::Path;

use memmap2::Mmap;
use primejpeg::Codestream;
use primejpeg::codestream::{ComponentSiz, TilePart};
use primejpeg::decode::geom::Rect;
use primejpeg::decode::image;
use primejpeg::jp2::{SIGNATURE, is_jp2};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use terrano_core::SampleFormat;

use crate::imagery::PixelGrid;

const MAX_WINDOW_BYTES: u64 = 64 << 20;

const DECODED_SAMPLE_BYTES: u64 = size_of::<i32>() as u64;

// primejpeg counts 160 bytes a code-block, 112 MB for 2 GiB of samples in 64 pixel blocks
const MAX_DECODER_ALLOCATION_BYTES: u64 = 256 << 20;

pub(crate) fn rows_per_window(
    cols: usize,
    samples: usize,
    tile_height: usize,
) -> Result<usize, String> {
    let row_bytes = cols as u64 * samples as u64 * DECODED_SAMPLE_BYTES;
    let rows_in_budget = (MAX_WINDOW_BYTES / row_bytes) as usize;
    if rows_in_budget == 0 {
        return Err(format!(
            "one row of {cols} pixels and {samples} bands takes {row_bytes} bytes to decode, \
             past the {MAX_WINDOW_BYTES} byte limit"
        ));
    }
    // windows that end inside a tile row decode that row twice
    let whole_tile_rows = rows_in_budget / tile_height * tile_height;
    Ok(if whole_tile_rows > 0 {
        whole_tile_rows
    } else {
        rows_in_budget
    })
}

pub(crate) fn sample_format(precision: u8, signed: bool) -> Result<SampleFormat, String> {
    match (signed, precision) {
        (false, 8) => Ok(SampleFormat::U8),
        (false, 1..=16) => Ok(SampleFormat::U16),
        (true, 1..=16) => Ok(SampleFormat::I16),
        _ => Err(format!(
            "{precision} bit JPEG 2000 samples are not served, the limit is 16"
        )),
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct GmlPlacement {
    pub(crate) grid: PixelGrid,
    pub(crate) epsg: Option<u32>,
}

fn srs_name_epsg(element: &BytesStart) -> Option<u32> {
    let attribute = element
        .attributes()
        .flatten()
        .find(|attribute| attribute.key.local_name().as_ref() == b"srsName")?;
    let srs_name = std::str::from_utf8(&attribute.value).ok()?;
    if !srs_name.to_ascii_lowercase().contains("epsg") {
        return None;
    }
    srs_name
        .rsplit(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn gml_numbers(text: &str) -> Option<Vec<f64>> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok())
        .collect()
}

enum GmlNumbers {
    Origin,
    OffsetVector,
}

pub(crate) fn gml_placement(xml: &[u8]) -> Option<GmlPlacement> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut inside_grid = false;
    let mut inside_origin = false;
    let mut numbers_element = None;
    let mut origin = None;
    let mut offset_vectors = Vec::new();
    let mut grid_epsg = None;
    let mut document_epsg = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(element) => {
                match element.local_name().as_ref() {
                    b"RectifiedGrid" => inside_grid = true,
                    b"origin" => inside_origin = inside_grid,
                    b"pos" | b"coordinates" if inside_origin => {
                        numbers_element = Some(GmlNumbers::Origin);
                    }
                    b"offsetVector" if inside_grid => {
                        numbers_element = Some(GmlNumbers::OffsetVector);
                    }
                    _ => {}
                }
                let epsg = srs_name_epsg(&element);
                document_epsg = document_epsg.or(epsg);
                if inside_grid {
                    grid_epsg = grid_epsg.or(epsg);
                }
            }
            Event::Text(text) => match numbers_element.take() {
                Some(GmlNumbers::Origin) => origin = gml_numbers(&text.decode().ok()?),
                Some(GmlNumbers::OffsetVector) => {
                    offset_vectors.push(gml_numbers(&text.decode().ok()?)?);
                }
                None => {}
            },
            Event::End(element) => {
                numbers_element = None;
                match element.local_name().as_ref() {
                    b"origin" => inside_origin = false,
                    b"RectifiedGrid" => break,
                    _ => {}
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
    let origin = origin?;
    let [first, second] = origin[..] else {
        return None;
    };
    let [column_step, row_step] = &offset_vectors[..] else {
        return None;
    };
    let [column_first, column_second] = column_step[..] else {
        return None;
    };
    let [row_first, row_second] = row_step[..] else {
        return None;
    };
    // gmljp2 files write either the crs axis order or x then y
    let is_x_first = column_second == 0.0 && row_first == 0.0;
    let is_y_first = column_first == 0.0 && row_second == 0.0;
    let (center_x, center_y, pixel_width, pixel_height) = if is_x_first {
        (first, second, column_first, -row_second)
    } else if is_y_first {
        (second, first, column_second, -row_first)
    } else {
        return None;
    };
    // gmljp2 origins are the center of the top left pixel
    Some(GmlPlacement {
        grid: PixelGrid {
            origin_x: center_x - pixel_width / 2.0,
            origin_y: center_y + pixel_height / 2.0,
            pixel_width,
            pixel_height,
        },
        epsg: grid_epsg.or(document_epsg),
    })
}

pub(crate) struct Jp2Layout {
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    pub(crate) samples: usize,
    pub(crate) precision: u8,
    pub(crate) signed: bool,
    pub(crate) tile_height: usize,
    pub(crate) first_opacity_band: Option<usize>,
    pub(crate) geotiff: Option<Vec<u8>>,
    pub(crate) gml_documents: Vec<Vec<u8>>,
}

struct Jp2Box {
    kind: [u8; 4],
    payload: Range<usize>,
}

fn box_at(file: &[u8], start: usize) -> Result<Jp2Box, String> {
    let cut_short = || format!("the box at byte {start} is cut short");
    let header = file.get(start..start + 8).ok_or_else(cut_short)?;
    let kind = [header[4], header[5], header[6], header[7]];
    let short_length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let (header_bytes, box_bytes) = match short_length {
        0 => (8, (file.len() - start) as u64),
        1 => {
            let long_length = file.get(start + 8..start + 16).ok_or_else(cut_short)?;
            let long_length = long_length
                .iter()
                .fold(0, |length, byte| length << 8 | u64::from(*byte));
            (16, long_length)
        }
        length => (8, u64::from(length)),
    };
    let payload_start = start + header_bytes;
    let bytes_left = (file.len() - payload_start) as u64;
    let payload_bytes = box_bytes
        .checked_sub(header_bytes as u64)
        .ok_or_else(cut_short)?;
    let is_codestream = &kind == b"jp2c";
    if payload_bytes > bytes_left && !is_codestream {
        return Err(cut_short());
    }
    Ok(Jp2Box {
        kind,
        payload: payload_start..payload_start + payload_bytes.min(bytes_left) as usize,
    })
}

#[derive(Default)]
struct Jp2Boxes<'a> {
    colour_specification: Option<&'a [u8]>,
    has_palette: bool,
    channel_definitions: &'a [u8],
    geotiff: Option<&'a [u8]>,
    gml_documents: Vec<&'a [u8]>,
    codestream: Range<usize>,
}

fn read_boxes(file: &[u8]) -> Result<Jp2Boxes<'_>, String> {
    const GEOTIFF_UUID: [u8; 16] = [
        0xb1, 0x4b, 0xf8, 0xbd, 0x08, 0x3d, 0x4b, 0x43, 0xa5, 0xae, 0x8c, 0xd7, 0xd5, 0xa6, 0xce,
        0x03,
    ];
    let mut boxes = Jp2Boxes::default();
    let mut association_end = 0;
    let mut start = SIGNATURE.len();
    while start < file.len() {
        let Jp2Box { kind, payload } = box_at(file, start)?;
        let is_associated = start < association_end;
        let bytes = &file[payload.clone()];
        start = payload.end;
        match &kind {
            b"jp2h" => start = payload.start,
            b"asoc" => {
                association_end = association_end.max(payload.end);
                start = payload.start;
            }
            b"xml " if is_associated => boxes.gml_documents.push(bytes),
            b"uuid" => {
                boxes.geotiff = boxes.geotiff.or(bytes.strip_prefix(&GEOTIFF_UUID));
            }
            b"colr" => {
                boxes.colour_specification = boxes.colour_specification.or(Some(bytes));
            }
            b"pclr" => boxes.has_palette = true,
            b"cdef" => boxes.channel_definitions = bytes,
            b"jp2c" => {
                boxes.codestream = payload;
                return Ok(boxes);
            }
            _ => {}
        }
    }
    Err("it has no codestream box".into())
}

fn unserved_colour_space(colour_specification: &[u8]) -> Option<&'static str> {
    const ENUMERATED: u8 = 1;
    let [ENUMERATED, _, _, space @ ..] = colour_specification else {
        return None;
    };
    match space.first_chunk().map(|bytes| u32::from_be_bytes(*bytes)) {
        Some(12) => Some("CMYK"),
        Some(14) => Some("CIE Lab"),
        Some(18) => Some("sYCC"),
        Some(24) => Some("eYCC"),
        _ => None,
    }
}

fn check_decodes_to_bands(boxes: &Jp2Boxes, components: &[ComponentSiz]) -> Result<(), String> {
    const CONVERT: &str = "convert it with gdal_translate -of COG -co COMPRESS=DEFLATE";
    if let Some(name) = boxes.colour_specification.and_then(unserved_colour_space) {
        return Err(format!(
            "the {name} colour space of this JPEG 2000 file is not served: {CONVERT}"
        ));
    }
    if boxes.has_palette {
        return Err(format!(
            "JPEG 2000 palettes are not served: {CONVERT} -expand rgb"
        ));
    }
    if components.iter().any(|c| c.dx != 1 || c.dy != 1) {
        return Err(format!(
            "subsampled JPEG 2000 components are not served: {CONVERT}"
        ));
    }
    let first = &components[0];
    let is_uniform = components
        .iter()
        .all(|c| c.precision == first.precision && c.signed == first.signed);
    if !is_uniform {
        return Err(format!(
            "JPEG 2000 components of different sample types are not served: {CONVERT}"
        ));
    }
    Ok(())
}

struct BandChannel {
    component: usize,
    is_opacity: bool,
}

fn band_channels(
    channel_definitions: &[u8],
    component_count: usize,
) -> Result<Vec<BandChannel>, String> {
    const COLOUR: u16 = 0;
    const OPACITY: u16 = 1;
    const PREMULTIPLIED_OPACITY: u16 = 2;
    let mut channels: Vec<BandChannel> = (0..component_count)
        .map(|component| BandChannel {
            component,
            is_opacity: false,
        })
        .collect();
    let (entry_count, entries) = match channel_definitions {
        [high, low, entries @ ..] => (u16::from_be_bytes([*high, *low]), entries),
        _ => (0, channel_definitions),
    };
    let (entries, _) = entries.as_chunks::<6>();
    for entry in entries.iter().take(usize::from(entry_count)) {
        let component = usize::from(u16::from_be_bytes([entry[0], entry[1]]));
        let channel_type = u16::from_be_bytes([entry[2], entry[3]]);
        let colour_number = usize::from(u16::from_be_bytes([entry[4], entry[5]]));
        let band = channels
            .iter()
            .position(|channel| channel.component == component)
            .ok_or_else(|| {
                format!(
                    "the channel definition box of this JPEG 2000 file describes component \
                     {component} of {component_count}"
                )
            })?;
        channels[band].is_opacity = matches!(channel_type, OPACITY | PREMULTIPLIED_OPACITY);
        if channel_type == COLOUR && (1..=component_count).contains(&colour_number) {
            channels.swap(band, colour_number - 1);
        }
    }
    Ok(channels)
}

fn has_every_declared_tile_part(codestream: &Codestream, bytes: &[u8]) -> bool {
    let declares_its_length = |part: &TilePart| bytes[part.offset + 6..part.offset + 10] != [0; 4];
    (0..codestream.siz.tile_count() as u32).all(|tile| {
        let parts: Vec<&TilePart> = codestream.parts(tile).collect();
        let declared_count = parts.iter().map(|part| part.parts).max();
        declared_count.map(usize::from) == Some(parts.len())
            && parts.into_iter().all(declares_its_length)
    })
}

fn parse_codestream(bytes: &[u8]) -> Result<Codestream, String> {
    const START_OF_TILE_PART: [u8; 4] = [0xff, 0x90, 0x00, 0x0a];
    // primejpeg takes about 650 bytes for each tile-part, and empty ones are 14 bytes in the file
    const MAX_TILE_PARTS: usize = 1 << 18;
    let tile_part_count = bytes
        .windows(START_OF_TILE_PART.len())
        .filter(|window| *window == START_OF_TILE_PART)
        .count();
    if tile_part_count > MAX_TILE_PARTS {
        return Err(format!(
            "it has {tile_part_count} tile-parts, past the limit of {MAX_TILE_PARTS}"
        ));
    }
    let codestream = Codestream::parse_strict(bytes).map_err(|e| e.to_string())?;
    // primejpeg decodes missing tiles and tile-parts as zeros, in strict parsing too
    let has_every_tile = codestream.tiles_seen() as u64 == codestream.siz.tile_count();
    if !has_every_tile || !codestream.has_eoc && !has_every_declared_tile_part(&codestream, bytes) {
        return Err("its codestream is cut short".into());
    }
    Ok(codestream)
}

pub(crate) struct Jp2File {
    pub(crate) layout: Jp2Layout,
    band_components: Vec<usize>,
    codestream: Codestream,
    codestream_range: Range<usize>,
    bytes: Mmap,
}

impl Jp2File {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        primejpeg::set_memory_limit(MAX_DECODER_ALLOCATION_BYTES);
        let unreadable = |reason: String| format!("not a readable JPEG 2000 file: {reason}");
        let file = File::open(path).map_err(|e| e.to_string())?;
        // uploads are never rewritten once they are stored
        let bytes = unsafe { Mmap::map(&file) }.map_err(|e| e.to_string())?;
        let boxes = if is_jp2(&bytes) {
            read_boxes(&bytes).map_err(unreadable)?
        } else {
            Jp2Boxes {
                codestream: 0..bytes.len(),
                ..Jp2Boxes::default()
            }
        };
        let codestream = parse_codestream(&bytes[boxes.codestream.clone()]).map_err(unreadable)?;

        let size = &codestream.siz;
        check_decodes_to_bands(&boxes, &size.components)?;
        let channels = band_channels(boxes.channel_definitions, size.components.len())?;
        let layout = Jp2Layout {
            cols: (size.width - size.x0) as usize,
            rows: (size.height - size.y0) as usize,
            samples: size.components.len(),
            precision: size.components[0].precision,
            signed: size.components[0].signed,
            tile_height: size.tile_height as usize,
            first_opacity_band: channels.iter().position(|channel| channel.is_opacity),
            geotiff: boxes.geotiff.map(<[u8]>::to_vec),
            gml_documents: boxes.gml_documents.iter().map(|xml| xml.to_vec()).collect(),
        };
        let codestream_range = boxes.codestream;
        Ok(Self {
            layout,
            band_components: channels.iter().map(|channel| channel.component).collect(),
            codestream,
            codestream_range,
            bytes,
        })
    }

    pub(crate) fn decode_rows(
        &self,
        window_rows: Range<usize>,
        format: SampleFormat,
    ) -> Result<Vec<u8>, String> {
        let layout = &self.layout;
        let size = &self.codestream.siz;
        let window = Rect {
            x0: size.x0,
            x1: size.width,
            y0: size.y0 + window_rows.start as u32,
            y1: size.y0 + window_rows.end as u32,
        };
        let codestream_bytes = &self.bytes[self.codestream_range.clone()];
        let (image, _) = image::decode(&self.codestream, codestream_bytes, 0, window)
            .map_err(|e| format!("this JPEG 2000 file cannot be decoded: {e}"))?;
        let rows = window_rows.len();
        let has_the_window = image.components.len() == layout.samples
            && image
                .components
                .iter()
                .all(|c| c.width as usize == layout.cols && c.height as usize == rows);
        if !has_the_window {
            return Err(format!(
                "rows {window_rows:?} of this JPEG 2000 file decoded to some other shape"
            ));
        }
        let bands: Vec<&[i32]> = self
            .band_components
            .iter()
            .map(|component| image.components[*component].data.as_slice())
            .collect();
        let pixel_bytes = layout.samples * format.bytes() as usize;
        let mut pixels = Vec::with_capacity(rows * layout.cols * pixel_bytes);
        for pixel in 0..rows * layout.cols {
            for band in &bands {
                format
                    .encode(f64::from(band[pixel]), &mut pixels)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests {
    use primejpeg::api::{EncodeSettings, encode_image, image_from_samples};

    use super::*;

    const UTM_GRID: &str = r#"<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml">
      <gml:boundedBy><gml:Envelope srsName="urn:ogc:def:crs:EPSG::32632"/></gml:boundedBy>
      <gml:RectifiedGrid dimension="2">
        <gml:limits><gml:GridEnvelope><gml:low>0 0</gml:low><gml:high>99 99</gml:high></gml:GridEnvelope></gml:limits>
        <gml:axisName>x</gml:axisName><gml:axisName>y</gml:axisName>
        <gml:origin>
          <gml:Point gml:id="origin" srsName="urn:ogc:def:crs:EPSG::32632">
            <gml:pos>500005 5000000</gml:pos>
          </gml:Point>
        </gml:origin>
        <gml:offsetVector srsName="urn:ogc:def:crs:EPSG::32632">10 0</gml:offsetVector>
        <gml:offsetVector srsName="urn:ogc:def:crs:EPSG::32632">0 -20</gml:offsetVector>
      </gml:RectifiedGrid>
    </gml:FeatureCollection>"#;

    #[test]
    fn a_gml_origin_is_the_center_of_the_top_left_pixel() {
        assert_eq!(
            gml_placement(UTM_GRID.as_bytes()),
            Some(GmlPlacement {
                grid: PixelGrid {
                    origin_x: 500000.0,
                    origin_y: 5000010.0,
                    pixel_width: 10.0,
                    pixel_height: 20.0,
                },
                epsg: Some(32632),
            })
        );
    }

    #[test]
    fn gml_vectors_in_latitude_longitude_order_are_read_by_their_shape() {
        let lat_first = r#"<gml:RectifiedGrid xmlns:gml="http://www.opengis.net/gml">
          <gml:origin><gml:Point srsName="http://www.opengis.net/def/crs/EPSG/0/4326">
            <gml:pos>46.995 7.005</gml:pos>
          </gml:Point></gml:origin>
          <gml:offsetVector>0 0.01</gml:offsetVector>
          <gml:offsetVector>-0.01 0</gml:offsetVector>
        </gml:RectifiedGrid>"#;
        let placement = gml_placement(lat_first.as_bytes()).unwrap();
        assert_eq!(placement.epsg, Some(4326));
        assert!((placement.grid.origin_x - 7.0).abs() < 1e-12);
        assert!((placement.grid.origin_y - 47.0).abs() < 1e-12);
        assert_eq!(placement.grid.pixel_width, 0.01);
        assert_eq!(placement.grid.pixel_height, 0.01);
    }

    #[test]
    fn a_rotated_gml_grid_has_no_placement() {
        let rotated = UTM_GRID.replace(">10 0<", ">10 1<");
        assert_eq!(gml_placement(rotated.as_bytes()), None);
    }

    #[test]
    fn xml_without_a_rectified_grid_has_no_placement() {
        assert_eq!(
            gml_placement(b"<metadata><title>scan</title></metadata>"),
            None
        );
        assert_eq!(gml_placement(b"not xml"), None);
    }

    #[test]
    fn srs_names_that_carry_no_epsg_code_name_no_crs() {
        let custom = UTM_GRID.replace("urn:ogc:def:crs:EPSG::32632", "gmljp2://xml/crs.gml#local");
        assert_eq!(gml_placement(custom.as_bytes()).unwrap().epsg, None);
    }

    fn codestream_of_tiles(tile_side: u32) -> Vec<u8> {
        let samples: Vec<i32> = (0..64 * 64).map(|i| i * 37 % 251).collect();
        let picture = image_from_samples(64, 64, 1, 8, false, true, &samples).unwrap();
        let settings = EncodeSettings {
            lossless: true,
            tiles: Some((tile_side, tile_side)),
            ..EncodeSettings::default()
        };
        encode_image(&picture, &settings).unwrap()
    }

    fn decoded(file: &[u8]) -> Result<Vec<u8>, String> {
        let stored = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(stored.path(), file).unwrap();
        let opened = Jp2File::open(stored.path())?;
        opened.decode_rows(0..opened.layout.rows, SampleFormat::U8)
    }

    #[test]
    fn a_file_is_refused_when_it_is_cut_anywhere_before_its_end_marker() {
        const END_MARKER_BYTES: usize = 2;
        let codestream = codestream_of_tiles(32);
        let jp2 = [&SIGNATURE[..], &jp2_box(b"jp2c", &codestream)].concat();
        for file in [codestream, jp2] {
            let pixels = decoded(&file).unwrap();
            let end_of_tiles = file.len() - END_MARKER_BYTES;
            assert_eq!(decoded(&file[..end_of_tiles]).unwrap(), pixels);
            for length in 0..end_of_tiles {
                assert!(decoded(&file[..length]).is_err(), "{length} bytes");
            }
        }
    }

    #[test]
    fn a_codestream_of_empty_tile_parts_is_refused() {
        let codestream = codestream_of_tiles(32);
        let first_tile_part = Codestream::parse_strict(&codestream).unwrap().tile_parts[0].offset;
        let empty_tile_part = [0xff, 0x90, 0, 10, 0, 0, 0, 0, 0, 14, 0, 0, 0xff, 0x93];
        let mut flood = codestream[..first_tile_part].to_vec();
        flood.extend(empty_tile_part.repeat(300_000));
        let reason = decoded(&flood).unwrap_err();
        assert!(reason.contains("300000 tile-parts"), "{reason}");
    }

    #[test]
    fn a_codestream_without_one_of_its_tiles_is_refused() {
        let codestream = codestream_of_tiles(32);
        let tile_part = &Codestream::parse_strict(&codestream).unwrap().tile_parts[1];
        let without_tile = [
            &codestream[..tile_part.offset],
            &codestream[tile_part.data.end..],
        ]
        .concat();
        let reason = decoded(&without_tile).unwrap_err();
        assert!(reason.contains("cut short"), "{reason}");
    }

    #[test]
    fn a_small_file_that_declares_vast_code_block_tables_is_refused() {
        let mut codestream = codestream_of_tiles(64);
        let mut overwrite = |at: usize, bytes: &[u8]| {
            codestream[at..at + bytes.len()].copy_from_slice(bytes);
        };
        // the width, height, tile width and tile height of the SIZ marker segment
        for at in [8, 24] {
            overwrite(at, &65535_u32.to_be_bytes());
            overwrite(at + 4, &32767_u32.to_be_bytes());
        }
        let coding_style = codestream
            .windows(2)
            .position(|marker| marker == [0xff, 0x52])
            .unwrap();
        // code-blocks of 4 by 4 samples
        codestream[coding_style + 10..coding_style + 12].fill(0);
        let stored = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(stored.path(), &codestream).unwrap();
        let file = Jp2File::open(stored.path()).unwrap();
        let decoded_bytes = file
            .decode_rows(0..256, SampleFormat::U8)
            .map(|pixels| pixels.len());
        let reason = decoded_bytes.unwrap_err();
        assert!(reason.contains("cannot allocate"), "{reason}");
    }

    fn jp2_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let length = (payload.len() + 8) as u32;
        [&length.to_be_bytes()[..], kind, payload].concat()
    }

    fn jp2_with_header_box(header_box: &[u8]) -> Vec<u8> {
        [
            &SIGNATURE[..],
            &jp2_box(b"jp2h", header_box),
            &jp2_box(b"jp2c", &codestream_of_tiles(32)),
        ]
        .concat()
    }

    #[test]
    fn colour_spaces_and_palettes_that_are_not_bands_are_refused_by_name() {
        for (space, name) in [(12, "CMYK"), (14, "CIE Lab"), (18, "sYCC"), (24, "eYCC")] {
            let specification = [1, 0, 0, 0, 0, 0, space];
            let reason =
                decoded(&jp2_with_header_box(&jp2_box(b"colr", &specification))).unwrap_err();
            assert!(reason.contains(name), "{reason}");
        }
        let greyscale = jp2_box(b"colr", &[1, 0, 0, 0, 0, 0, 17]);
        assert!(decoded(&jp2_with_header_box(&greyscale)).is_ok());
        let reason = decoded(&jp2_with_header_box(&jp2_box(b"pclr", &[0]))).unwrap_err();
        assert!(reason.contains("palettes"), "{reason}");
    }

    #[test]
    fn channel_definitions_order_the_colour_bands() {
        let blue_first = [0, 3, 0, 0, 0, 0, 0, 3, 0, 1, 0, 0, 0, 2, 0, 2, 0, 0, 0, 1];
        let channels = band_channels(&blue_first, 3).unwrap();
        let components: Vec<usize> = channels.iter().map(|channel| channel.component).collect();
        assert_eq!(components, [2, 1, 0]);
        assert!(band_channels(&blue_first, 2).is_err());
    }

    #[test]
    fn windows_hold_whole_tile_rows_when_a_tile_row_fits_the_budget() {
        // 1024 cols of one band are 4096 bytes a row
        assert_eq!(rows_per_window(1024, 1, 1024).unwrap(), 16384);
        assert_eq!(rows_per_window(1024, 1, 5000).unwrap(), 15000);
    }

    #[test]
    fn a_tile_taller_than_the_budget_is_cut_at_the_budget() {
        assert_eq!(rows_per_window(1024, 1, 40000).unwrap(), 16384);
    }

    #[test]
    fn a_row_past_the_budget_is_refused() {
        assert!(rows_per_window(65535, 300, 1).is_err());
    }

    #[test]
    fn sample_formats_hold_the_precision() {
        assert_eq!(sample_format(8, false), Ok(SampleFormat::U8));
        assert_eq!(sample_format(1, false), Ok(SampleFormat::U16));
        assert_eq!(sample_format(12, false), Ok(SampleFormat::U16));
        assert_eq!(sample_format(16, true), Ok(SampleFormat::I16));
        assert!(sample_format(17, false).is_err());
    }
}
