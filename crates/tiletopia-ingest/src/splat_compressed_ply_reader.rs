use crate::IngestError;
use crate::splat_ply_reader::{
    FLOAT_TYPES, HIGHER_DEGREE_PREFIX, PlyElement, PlyHeader, RecordLayout, float_at,
    higher_degree_properties, owned, pack, read_record, spz_coefficient_index,
};
use crate::splat_reader::{parse_error, splat_count_within};
use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;
use tiletopia_core::splat_record::{GaussianSplat, MAXIMUM_HIGHER_DEGREE_COEFFICIENTS};
use tiletopia_core::splat_store::{SplatCollector, report_every_few_splats};
use tiletopia_core::tiling_progress::TilingProgress;

// supersplat writes the bounds of each 256 splats in one chunk record
const SPLATS_PER_CHUNK: u64 = 256;
const PACKED_POSITION: &str = "packed_position";
const VERTEX_PROPERTIES: [&str; 4] = [
    PACKED_POSITION,
    "packed_rotation",
    "packed_scale",
    "packed_color",
];
const CHUNK_PROPERTIES: [&str; 12] = [
    "min_x",
    "min_y",
    "min_z",
    "max_x",
    "max_y",
    "max_z",
    "min_scale_x",
    "min_scale_y",
    "min_scale_z",
    "max_scale_x",
    "max_scale_y",
    "max_scale_z",
];
const CHUNK_COLOR_PROPERTIES: [&str; 6] = ["min_r", "min_g", "min_b", "max_r", "max_g", "max_b"];
// older files have no colour bounds and store colours from 0 to 1
const UNIT_COLOR_BOUNDS: [f32; 6] = [0.0, 0.0, 0.0, 1.0, 1.0, 1.0];
const UNSIGNED_TYPES: [&str; 2] = ["uint", "uint32"];
const BYTE_TYPES: [&str; 2] = ["uchar", "uint8"];
const SPHERICAL_HARMONIC_DEGREE_0: f32 = 0.282_094_8;

pub(crate) fn is_compressed_vertex(vertex: &PlyElement) -> bool {
    vertex
        .properties
        .iter()
        .any(|property| property.name == PACKED_POSITION)
}

struct ElementReader<'a> {
    layout: RecordLayout<'a>,
    reader: BufReader<File>,
    record: Vec<u8>,
}

fn element_reader<'a>(
    path: &Path,
    header: &'a PlyHeader,
    name: &str,
) -> Result<Option<ElementReader<'a>>, IngestError> {
    let mut start = header.bytes;
    for element in &header.elements {
        let layout = RecordLayout::new(path, element)?;
        if element.name != name {
            let element_bytes = element.count.checked_mul(layout.stride as u64);
            start = element_bytes
                .and_then(|bytes| start.checked_add(bytes))
                .ok_or_else(|| {
                    parse_error(path, format!("{} count {}", element.name, element.count))
                })?;
            continue;
        }
        let mut reader = BufReader::new(File::open(path)?);
        reader.seek(SeekFrom::Start(start))?;
        return Ok(Some(ElementReader {
            record: vec![0; layout.stride],
            layout,
            reader,
        }));
    }
    Ok(None)
}

pub(crate) fn read(
    path: &Path,
    header: &PlyHeader,
    maximum_splats: u64,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<SplatCollector, IngestError> {
    header.check_format(path)?;
    let vertex = header
        .element("vertex")
        .expect("a splat PLY is known by its vertex element");
    let splat_count = splat_count_within(path, vertex.count, maximum_splats)?;
    let mut splats = element_reader(path, header, "vertex")?.expect("the header has a vertex");
    let splat_offsets =
        splats
            .layout
            .offsets_of(path, &owned(&VERTEX_PROPERTIES), UNSIGNED_TYPES)?;

    let mut chunks = element_reader(path, header, "chunk")?
        .ok_or_else(|| parse_error(path, "the compressed splat PLY has no chunk element"))?;
    let has_color_bounds = chunks.layout.has(CHUNK_COLOR_PROPERTIES[0]);
    let mut chunk_properties = owned(&CHUNK_PROPERTIES);
    if has_color_bounds {
        chunk_properties.extend(owned(&CHUNK_COLOR_PROPERTIES));
    }
    let chunk_offsets = chunks
        .layout
        .offsets_of(path, &chunk_properties, FLOAT_TYPES)?;
    let chunk_count = header.element("chunk").map_or(0, |chunk| chunk.count);
    if chunk_count != splat_count.div_ceil(SPLATS_PER_CHUNK) {
        return Err(parse_error(
            path,
            format!(
                "{chunk_count} chunks for {splat_count} splats, where each has {SPLATS_PER_CHUNK}"
            ),
        ));
    }

    let mut harmonics = element_reader(path, header, "sh")?;
    let mut degree = 0;
    let mut harmonic_offsets = Vec::new();
    if let (Some(reader), Some(element)) = (&harmonics, header.element("sh")) {
        if element.count != splat_count {
            return Err(parse_error(
                path,
                format!(
                    "{} {HIGHER_DEGREE_PREFIX} records for {splat_count} splats",
                    element.count
                ),
            ));
        }
        let properties = higher_degree_properties(path, element)?;
        degree = properties.degree;
        harmonic_offsets = reader
            .layout
            .offsets_of(path, &properties.names, BYTE_TYPES)?;
    }

    let mut collector = SplatCollector::new(output_dir, degree)?;
    let mut bounds = [0f32; CHUNK_PROPERTIES.len() + CHUNK_COLOR_PROPERTIES.len()];
    bounds[CHUNK_PROPERTIES.len()..].copy_from_slice(&UNIT_COLOR_BOUNDS);
    let read_splats = progress.steps(splat_count as usize);
    for splat_index in 0..splat_count {
        report_every_few_splats(&read_splats, splat_index)?;
        if splat_index % SPLATS_PER_CHUNK == 0 {
            read_record(
                path,
                &mut chunks.reader,
                &mut chunks.record,
                splat_index,
                splat_count,
            )?;
            for ((bound, offset), name) in
                bounds.iter_mut().zip(&chunk_offsets).zip(&chunk_properties)
            {
                *bound = float_at(&chunks.record, *offset);
                if !bound.is_finite() {
                    let chunk = splat_index / SPLATS_PER_CHUNK;
                    return Err(parse_error(
                        path,
                        format!("chunk {chunk}: {name} is {bound}"),
                    ));
                }
            }
        }
        read_record(
            path,
            &mut splats.reader,
            &mut splats.record,
            splat_index,
            splat_count,
        )?;
        let packed = |property: usize| {
            let start = splat_offsets[property];
            let bytes = splats.record[start..start + 4].try_into();
            u32::from_le_bytes(bytes.expect("four bytes"))
        };
        let [red, green, blue, opacity] = [24, 16, 8, 0].map(|shift| unit(packed(3) >> shift, 8));
        let display_color = between(&bounds[12..18], [red, green, blue]);

        let mut higher_degree_coefficients = [0f32; MAXIMUM_HIGHER_DEGREE_COEFFICIENTS];
        if let Some(harmonics) = &mut harmonics {
            read_record(
                path,
                &mut harmonics.reader,
                &mut harmonics.record,
                splat_index,
                splat_count,
            )?;
            for (property, offset) in harmonic_offsets.iter().enumerate() {
                let index = spz_coefficient_index(property, harmonic_offsets.len());
                higher_degree_coefficients[index] = coefficient(harmonics.record[*offset]);
            }
        }
        let splat = GaussianSplat {
            position: between(&bounds[0..6], unit_11_10_11(packed(0))),
            log_scale: between(&bounds[6..12], unit_11_10_11(packed(2))),
            rotation_xyzw: rotation(packed(1)),
            opacity,
            color_dc: display_color.map(|value| (value - 0.5) / SPHERICAL_HARMONIC_DEGREE_0),
            higher_degree_coefficients,
        };
        collector.push(&pack(path, &splat, splat_index)?)?;
    }
    Ok(collector)
}

fn unit(value: u32, bits: u32) -> f32 {
    let largest = (1u32 << bits) - 1;
    (value & largest) as f32 / largest as f32
}

fn unit_11_10_11(value: u32) -> [f32; 3] {
    [
        unit(value >> 21, 11),
        unit(value >> 11, 10),
        unit(value, 11),
    ]
}

fn between(bounds: &[f32], fractions: [f32; 3]) -> [f32; 3] {
    [0, 1, 2]
        .map(|axis| bounds[axis] * (1.0 - fractions[axis]) + bounds[axis + 3] * fractions[axis])
}

fn rotation(value: u32) -> [f32; 4] {
    let smaller =
        [20, 10, 0].map(|shift| (unit(value >> shift, 10) - 0.5) * std::f32::consts::SQRT_2);
    let sum_of_squares: f32 = smaller.iter().map(|component| component * component).sum();
    let mut scalar_first = [0.0; 4];
    let largest = (value >> 30) as usize;
    scalar_first[largest] = (1.0 - sum_of_squares).max(0.0).sqrt();
    let others = (0..4).filter(|&component| component != largest);
    for (component, value) in others.zip(smaller) {
        scalar_first[component] = value;
    }
    let [w, x, y, z] = scalar_first;
    [x, y, z, w]
}

fn coefficient(value: u8) -> f32 {
    // supersplat puts the ends of its -4 to 4 range on 0 and 255, and other values mid step
    let fraction = match value {
        0 => 0.0,
        255 => 1.0,
        _ => (f32::from(value) + 0.5) / 256.0,
    };
    (fraction - 0.5) * 8.0
}
