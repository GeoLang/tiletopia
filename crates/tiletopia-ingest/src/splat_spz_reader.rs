use crate::IngestError;
use crate::splat_georeference::{GEOREFERENCE_EXTENSION, Georeference};
use crate::splat_reader::{AxisDirections, SPLAT_PLY_AXES, parse_error, splat_count_within};
use flate2::read::GzDecoder;
use ruzstd::decoding::StreamingDecoder;
use std::fs::File;
use std::io::{BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use tiletopia_core::splat_record::{
    MAXIMUM_HIGHER_DEGREE_COEFFICIENTS, PackedSplat, SPZ_HEADER_BYTES, SPZ_MAGIC,
    SPZ_POSITION_BYTES, SpzAttributes, pack_rotation,
};
use tiletopia_core::splat_store::{SplatCollector, report_every_few_splats};
use tiletopia_core::tiling_progress::{TilingProgress, TilingSteps};

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const ZSTD_HEADER_BYTES: usize = 32;
const FLAG_HAS_EXTENSIONS: u8 = 2;
const COEFFICIENT_COUNTS: [usize; 5] = [0, 9, 24, 45, 72];
// spz positions are 24 bit numbers
const MOST_FRACTIONAL_BITS: u8 = 23;
const MOST_EXTENSION_BYTES: u64 = 1 << 20;
const COORDINATE_SYSTEM_EXTENSION: u32 = 0xadbe_0003;
const COLUMNS_FILE: &str = "spz_columns";
const UNPACKING: Range<f64> = 0.0..0.5;
const COLLECTING: Range<f64> = 0.5..1.0;

const LEFT: [f64; 3] = [-1.0, 0.0, 0.0];
const RIGHT: [f64; 3] = [1.0, 0.0, 0.0];
const FRONT: [f64; 3] = [0.0, 1.0, 0.0];
const BACK: [f64; 3] = [0.0, -1.0, 0.0];
const UP: [f64; 3] = [0.0, 0.0, 1.0];
const DOWN: [f64; 3] = [0.0, 0.0, -1.0];
const DEFAULT_AXES: AxisDirections = [RIGHT, UP, BACK];

struct NamedAxes {
    name: &'static str,
    directions: Option<AxisDirections>,
}

const fn turned(name: &'static str, directions: AxisDirections) -> NamedAxes {
    NamedAxes {
        name,
        directions: Some(directions),
    }
}

const fn mirrored(name: &'static str) -> NamedAxes {
    NamedAxes {
        name,
        directions: None,
    }
}

// the order of the CoordinateSystem numbers spz writes, from 1
const COORDINATE_SYSTEMS: [NamedAxes; 16] = [
    turned("LDB", [LEFT, DOWN, BACK]),
    mirrored("RDB"),
    mirrored("LUB"),
    turned("RUB", DEFAULT_AXES),
    mirrored("LDF"),
    turned("RDF", [RIGHT, DOWN, FRONT]),
    turned("LUF", [LEFT, UP, FRONT]),
    mirrored("RUF"),
    turned("LFD", [LEFT, FRONT, DOWN]),
    mirrored("RFD"),
    mirrored("LFU"),
    turned("RFU", SPLAT_PLY_AXES),
    mirrored("LBD"),
    turned("RBD", [RIGHT, BACK, DOWN]),
    turned("LBU", [LEFT, BACK, UP]),
    mirrored("RBU"),
];

pub(crate) struct SpzCapture {
    pub(crate) collector: SplatCollector,
    pub(crate) axes: AxisDirections,
    pub(crate) georeference: Option<Result<Georeference, String>>,
}

struct SpzExtensions {
    axes: AxisDirections,
    georeference: Option<Result<Georeference, String>>,
}

struct SpzHeader {
    version: u32,
    splat_count: u64,
    degree: usize,
    fractional_bits: u8,
    has_extensions: bool,
}

struct SpzColumns {
    positions: u64,
    alphas: u64,
    colors: u64,
    scales: u64,
    rotations: u64,
    coefficients: u64,
}

impl SpzHeader {
    fn parse(path: &Path, bytes: &[u8], maximum_splats: u64) -> Result<Self, IngestError> {
        let word =
            |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("four"));
        if word(0) != SPZ_MAGIC {
            return Err(parse_error(path, "not an SPZ file"));
        }
        let header = Self {
            version: word(4),
            splat_count: u64::from(word(8)),
            degree: usize::from(bytes[12]),
            fractional_bits: bytes[13],
            has_extensions: bytes[14] & FLAG_HAS_EXTENSIONS != 0,
        };
        if !(2..=4).contains(&header.version) {
            return Err(parse_error(
                path,
                format!(
                    "SPZ version {}: versions 2, 3 and 4 are read",
                    header.version
                ),
            ));
        }
        if header.degree >= COEFFICIENT_COUNTS.len() {
            return Err(parse_error(
                path,
                format!(
                    "spherical harmonics degree {}: SPZ has 0 to 4",
                    header.degree
                ),
            ));
        }
        if header.fractional_bits > MOST_FRACTIONAL_BITS {
            return Err(parse_error(
                path,
                format!(
                    "{} fractional bits: SPZ positions have at most {MOST_FRACTIONAL_BITS}",
                    header.fractional_bits
                ),
            ));
        }
        splat_count_within(path, header.splat_count, maximum_splats)?;
        Ok(header)
    }

    fn rotation_bytes(&self) -> usize {
        if self.version == 2 { 3 } else { 4 }
    }

    fn columns(&self) -> SpzColumns {
        SpzColumns {
            positions: self.splat_count * SPZ_POSITION_BYTES as u64,
            alphas: self.splat_count,
            colors: self.splat_count * 3,
            scales: self.splat_count * 3,
            rotations: self.splat_count * self.rotation_bytes() as u64,
            coefficients: self.splat_count * COEFFICIENT_COUNTS[self.degree] as u64,
        }
    }
}

impl SpzColumns {
    fn lengths(&self) -> [u64; 6] {
        [
            self.positions,
            self.alphas,
            self.colors,
            self.scales,
            self.rotations,
            self.coefficients,
        ]
    }
}

pub(crate) fn read(
    path: &Path,
    maximum_splats: u64,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<SpzCapture, IngestError> {
    let mut file = BufReader::new(File::open(path)?);
    let mut magic = [0; 2];
    read_header_bytes(path, &mut file, &mut magic)?;
    file.rewind()?;
    if magic == GZIP_MAGIC {
        read_gzip(path, file, maximum_splats, output_dir, progress)
    } else {
        read_zstd(path, file, maximum_splats, output_dir, progress)
    }
}

fn read_gzip(
    path: &Path,
    file: BufReader<File>,
    maximum_splats: u64,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<SpzCapture, IngestError> {
    let mut decoder = GzDecoder::new(file);
    let mut header_bytes = [0; SPZ_HEADER_BYTES];
    read_header_bytes(path, &mut decoder, &mut header_bytes)?;
    let header = SpzHeader::parse(path, &header_bytes, maximum_splats)?;
    if header.version == 4 {
        return Err(parse_error(path, "SPZ version 4 inside gzip"));
    }
    let collector = new_collector(output_dir, &header)?;
    let mut columns = BufWriter::new(File::create(collector.work_directory().join(COLUMNS_FILE))?);
    let column_bytes = header.columns().lengths().iter().sum::<u64>();
    let unpacked = progress.part(UNPACKING).steps(column_bytes as usize);
    copy_exactly(path, &mut decoder, &mut columns, column_bytes, &unpacked)?;
    columns.flush()?;

    let mut extensions = Vec::new();
    if header.has_extensions {
        decoder
            .take(MOST_EXTENSION_BYTES)
            .read_to_end(&mut extensions)
            .map_err(|error| parse_error(path, error))?;
    }
    let extensions = read_extensions(path, &extensions)?;
    collect(&header, collector, extensions, &progress.part(COLLECTING))
}

fn read_zstd(
    path: &Path,
    mut file: BufReader<File>,
    maximum_splats: u64,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<SpzCapture, IngestError> {
    let mut header_bytes = [0; ZSTD_HEADER_BYTES];
    read_header_bytes(path, &mut file, &mut header_bytes)?;
    let header = SpzHeader::parse(path, &header_bytes, maximum_splats)?;
    if header.version != 4 {
        return Err(parse_error(
            path,
            format!("SPZ version {} without gzip", header.version),
        ));
    }
    let stream_count = usize::from(header_bytes[15]);
    let table_offset = u64::from(u32::from_le_bytes(
        header_bytes[16..20].try_into().expect("four bytes"),
    ));
    let extension_bytes = table_offset
        .checked_sub(ZSTD_HEADER_BYTES as u64)
        .ok_or_else(|| parse_error(path, "the SPZ stream table starts inside the header"))?;
    let mut extensions = Vec::new();
    if header.has_extensions {
        file.by_ref()
            .take(extension_bytes.min(MOST_EXTENSION_BYTES))
            .read_to_end(&mut extensions)?;
    }
    let extensions = read_extensions(path, &extensions)?;

    let column_lengths = header.columns().lengths();
    let expected: Vec<u64> = column_lengths
        .into_iter()
        .filter(|&length| length > 0)
        .collect();
    if stream_count != expected.len() {
        return Err(parse_error(
            path,
            format!(
                "{stream_count} SPZ streams, where degree {} has {}",
                header.degree,
                expected.len()
            ),
        ));
    }
    file.seek(SeekFrom::Start(table_offset))?;
    let mut table = vec![0; stream_count * 16];
    read_header_bytes(path, &mut file, &mut table)?;

    let collector = new_collector(output_dir, &header)?;
    let mut columns = BufWriter::new(File::create(collector.work_directory().join(COLUMNS_FILE))?);
    let unpacked = progress
        .part(UNPACKING)
        .steps(column_lengths.iter().sum::<u64>() as usize);
    let mut stream_start = table_offset + table.len() as u64;
    for (entry, column_bytes) in table.as_chunks::<16>().0.iter().zip(expected) {
        let compressed_bytes = u64::from_le_bytes(entry[..8].try_into().expect("eight bytes"));
        let stated_bytes = u64::from_le_bytes(entry[8..].try_into().expect("eight bytes"));
        if stated_bytes != column_bytes {
            return Err(parse_error(
                path,
                format!(
                    "an SPZ stream has {stated_bytes} bytes, where its column has {column_bytes}"
                ),
            ));
        }
        file.seek(SeekFrom::Start(stream_start))?;
        // ruzstd refuses a window over 128 MiB
        let mut decoder = StreamingDecoder::new(file.by_ref().take(compressed_bytes))
            .map_err(|error| parse_error(path, error))?;
        copy_exactly(path, &mut decoder, &mut columns, column_bytes, &unpacked)?;
        stream_start = stream_start
            .checked_add(compressed_bytes)
            .ok_or_else(|| parse_error(path, "the SPZ stream table names too many bytes"))?;
    }
    columns.flush()?;
    collect(&header, collector, extensions, &progress.part(COLLECTING))
}

fn read_header_bytes(
    path: &Path,
    reader: &mut impl Read,
    bytes: &mut [u8],
) -> Result<(), IngestError> {
    reader
        .read_exact(bytes)
        .map_err(|error| match error.kind() {
            ErrorKind::UnexpectedEof => parse_error(path, "the file ends inside its header"),
            _ => IngestError::Io(error),
        })
}

fn new_collector(output_dir: &Path, header: &SpzHeader) -> Result<SplatCollector, IngestError> {
    // splat tiles hold no degree 4 coefficients
    let kept_degree = header.degree.min(3) as u8;
    Ok(SplatCollector::new(output_dir, kept_degree)?)
}

fn copy_exactly(
    path: &Path,
    reader: &mut impl Read,
    writer: &mut impl Write,
    bytes: u64,
    copied: &TilingSteps<'_>,
) -> Result<(), IngestError> {
    let mut buffer = vec![0; 1 << 16];
    let mut left = bytes;
    while left > 0 {
        let wanted = left.min(buffer.len() as u64) as usize;
        let read = reader
            .read(&mut buffer[..wanted])
            .map_err(|error| parse_error(path, error))?;
        if read == 0 {
            return Err(parse_error(
                path,
                format!("the file ends {left} bytes before its last splat"),
            ));
        }
        writer.write_all(&buffer[..read])?;
        left -= read as u64;
        copied.finish(read).map_err(std::io::Error::from)?;
    }
    Ok(())
}

fn read_extensions(path: &Path, mut records: &[u8]) -> Result<SpzExtensions, IngestError> {
    let mut axes = None;
    let mut georeference = None;
    while let Some((head, rest)) = records.split_first_chunk::<8>() {
        let [kind, length] = [0, 4]
            .map(|start| u32::from_le_bytes(head[start..start + 4].try_into().expect("four")));
        let Some((payload, following)) = rest.split_at_checked(length as usize) else {
            break;
        };
        records = following;
        match kind {
            COORDINATE_SYSTEM_EXTENSION if axes.is_none() => {
                axes = Some(stored_axes(path, payload)?);
            }
            GEOREFERENCE_EXTENSION if georeference.is_none() => {
                georeference = Some(Georeference::parse(payload));
            }
            _ => {}
        }
    }
    Ok(SpzExtensions {
        axes: axes.unwrap_or(DEFAULT_AXES),
        georeference,
    })
}

fn stored_axes(path: &Path, payload: &[u8]) -> Result<AxisDirections, IngestError> {
    let number = payload
        .first_chunk::<4>()
        .map(|bytes| u32::from_le_bytes(*bytes) as usize);
    let axes = number
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| COORDINATE_SYSTEMS.get(index))
        .ok_or_else(|| parse_error(path, format!("SPZ coordinate system {number:?} is unknown")))?;
    axes.directions.ok_or_else(|| {
        parse_error(
            path,
            format!(
                "the SPZ coordinate system {} is left handed: save the file as RUB",
                axes.name
            ),
        )
    })
}

pub(crate) fn may_have_georeference(path: &Path) -> Result<bool, IngestError> {
    let mut file = BufReader::new(File::open(path)?);
    let mut magic = [0; 2];
    read_header_bytes(path, &mut file, &mut magic)?;
    file.rewind()?;
    let mut header = [0; SPZ_HEADER_BYTES];
    if magic == GZIP_MAGIC {
        // versions 2 and 3 have their extensions after the last splat, inside the gzip
        read_header_bytes(path, &mut GzDecoder::new(file), &mut header)?;
    } else {
        read_header_bytes(path, &mut file, &mut header)?;
    }
    Ok(SpzHeader::parse(path, &header, u64::MAX)?.has_extensions)
}

fn collect(
    header: &SpzHeader,
    mut collector: SplatCollector,
    extensions: SpzExtensions,
    progress: &TilingProgress<'_>,
) -> Result<SpzCapture, IngestError> {
    let columns_path = collector.work_directory().join(COLUMNS_FILE);
    let mut start = 0;
    let mut readers = Vec::with_capacity(6);
    for length in header.columns().lengths() {
        let mut reader = BufReader::with_capacity(1 << 16, File::open(&columns_path)?);
        reader.seek(SeekFrom::Start(start))?;
        readers.push(reader);
        start += length;
    }
    let [positions, alphas, colors, scales, rotations, coefficients] = readers.as_mut_slice()
    else {
        unreachable!("six columns");
    };

    let position_step = 1.0 / f64::from(1u32 << header.fractional_bits);
    let coefficient_count = COEFFICIENT_COUNTS[header.degree];
    let kept_coefficients = coefficient_count.min(MAXIMUM_HIGHER_DEGREE_COEFFICIENTS);
    let mut position = [0; SPZ_POSITION_BYTES];
    let mut alpha = [0; 1];
    let mut color = [0; 3];
    let mut scale = [0; 3];
    let mut rotation = [0; 4];
    let mut coefficient = [0; COEFFICIENT_COUNTS[4]];
    let collected = progress.steps(header.splat_count as usize);
    for splat_index in 0..header.splat_count {
        report_every_few_splats(&collected, splat_index)?;
        positions.read_exact(&mut position)?;
        alphas.read_exact(&mut alpha)?;
        colors.read_exact(&mut color)?;
        scales.read_exact(&mut scale)?;
        rotations.read_exact(&mut rotation[..header.rotation_bytes()])?;
        coefficients.read_exact(&mut coefficient[..coefficient_count])?;
        let packed_rotation = if header.version == 2 {
            first_three_rotation(rotation)
        } else {
            rotation
        };
        let coordinates = [0, 3, 6].map(|start| {
            let fixed =
                i32::from_le_bytes([0, position[start], position[start + 1], position[start + 2]])
                    >> 8;
            (f64::from(fixed) * position_step) as f32
        });
        collector.push(&PackedSplat::from_spz(
            coordinates,
            SpzAttributes {
                alpha: alpha[0],
                color,
                scale,
                rotation: packed_rotation,
                higher_degree_coefficients: &coefficient[..kept_coefficients],
            },
        ))?;
    }
    std::fs::remove_file(&columns_path)?;
    Ok(SpzCapture {
        collector,
        axes: extensions.axes,
        georeference: extensions.georeference,
    })
}

fn first_three_rotation(bytes: [u8; 4]) -> [u8; 4] {
    let [x, y, z] = [0, 1, 2].map(|component| f32::from(bytes[component]) / 127.5 - 1.0);
    let w = (1.0 - (x * x + y * y + z * z)).max(0.0).sqrt();
    pack_rotation([x, y, z, w]).expect("one component of 127.5 steps is never zero")
}
