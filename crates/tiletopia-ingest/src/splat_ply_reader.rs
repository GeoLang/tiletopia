use crate::IngestError;
use crate::splat_reader::{parse_error, splat_count_within};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::Path;
use tiletopia_core::splat_record::{
    GaussianSplat, HIGHER_DEGREE_COEFFICIENT_COUNTS, MAXIMUM_HIGHER_DEGREE_COEFFICIENTS,
    PackedSplat,
};
use tiletopia_core::splat_store::{SplatCollector, report_every_few_splats};
use tiletopia_core::tiling_progress::TilingProgress;

const POSITION_PROPERTIES: [&str; 3] = ["x", "y", "z"];
const OPACITY: &str = "opacity";
// 3dgs training writes these vertex properties besides position
const SPLAT_PROPERTIES: [&str; 11] = [
    "f_dc_0", "f_dc_1", "f_dc_2", OPACITY, "scale_0", "scale_1", "scale_2", "rot_0", "rot_1",
    "rot_2", "rot_3",
];
const REQUIRED_PROPERTY_COUNT: usize = POSITION_PROPERTIES.len() + SPLAT_PROPERTIES.len();
pub(crate) const HIGHER_DEGREE_PREFIX: &str = "f_rest_";
const LONGEST_HEADER_LINE: u64 = 1024;
const MOST_HEADER_LINES: usize = 1024;

pub(crate) struct PlyProperty {
    pub(crate) name: String,
    type_name: String,
    is_list: bool,
}

pub(crate) struct PlyElement {
    pub(crate) name: String,
    pub(crate) count: u64,
    pub(crate) properties: Vec<PlyProperty>,
}

pub(crate) struct PlyHeader {
    format: String,
    pub(crate) bytes: u64,
    pub(crate) elements: Vec<PlyElement>,
}

impl PlyHeader {
    pub(crate) fn element(&self, name: &str) -> Option<&PlyElement> {
        self.elements.iter().find(|element| element.name == name)
    }

    pub(crate) fn check_format(&self, path: &Path) -> Result<(), IngestError> {
        if self.format == "binary_little_endian" {
            return Ok(());
        }
        Err(parse_error(
            path,
            format!(
                "a splat PLY must be binary_little_endian, this one is {}",
                self.format
            ),
        ))
    }
}

pub(crate) fn read_header(
    path: &Path,
    reader: &mut BufReader<File>,
) -> Result<PlyHeader, IngestError> {
    let mut header = PlyHeader {
        format: String::new(),
        bytes: 0,
        elements: Vec::new(),
    };
    let mut line = String::new();
    for line_number in 0..MOST_HEADER_LINES {
        line.clear();
        let line_bytes = reader
            .by_ref()
            .take(LONGEST_HEADER_LINE)
            .read_line(&mut line)?;
        header.bytes += line_bytes as u64;
        if line_bytes == 0 {
            return Err(parse_error(path, "the file ends before end_header"));
        }
        if !line.ends_with('\n') {
            return Err(parse_error(
                path,
                format!("a header line is longer than {LONGEST_HEADER_LINE} bytes"),
            ));
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if line_number == 0 {
            if words != ["ply"] {
                return Err(parse_error(path, "not a PLY file"));
            }
            continue;
        }
        match (words.as_slice(), header.elements.last_mut()) {
            (["end_header"], _) => return Ok(header),
            (["format", format, _version], _) => header.format = format.to_string(),
            (["element", name, count], _) => header.elements.push(PlyElement {
                name: name.to_string(),
                count: count
                    .parse()
                    .map_err(|_| parse_error(path, format!("{name} count {count}")))?,
                properties: Vec::new(),
            }),
            (["property", "list", _, _, name], Some(element)) => {
                element.properties.push(PlyProperty {
                    name: name.to_string(),
                    type_name: String::new(),
                    is_list: true,
                })
            }
            (["property", type_name, name], Some(element)) => {
                element.properties.push(PlyProperty {
                    name: name.to_string(),
                    type_name: type_name.to_string(),
                    is_list: false,
                })
            }
            _ => {}
        }
    }
    Err(parse_error(
        path,
        format!("the header is longer than {MOST_HEADER_LINES} lines"),
    ))
}

pub(crate) fn is_splat_vertex(vertex: &PlyElement) -> bool {
    vertex.properties.iter().any(|property| {
        SPLAT_PROPERTIES.contains(&property.name.as_str())
            || property.name.starts_with(HIGHER_DEGREE_PREFIX)
    })
}

fn scalar_bytes(type_name: &str) -> Option<usize> {
    match type_name {
        "char" | "int8" | "uchar" | "uint8" => Some(1),
        "short" | "int16" | "ushort" | "uint16" => Some(2),
        "int" | "int32" | "uint" | "uint32" | "float" | "float32" => Some(4),
        "double" | "float64" => Some(8),
        _ => None,
    }
}

pub(crate) struct RecordLayout<'a> {
    element: &'a PlyElement,
    offsets: Vec<usize>,
    pub(crate) stride: usize,
}

impl<'a> RecordLayout<'a> {
    pub(crate) fn new(path: &Path, element: &'a PlyElement) -> Result<Self, IngestError> {
        let mut offsets = Vec::with_capacity(element.properties.len());
        let mut stride = 0;
        for property in &element.properties {
            if property.is_list {
                return Err(parse_error(
                    path,
                    format!(
                        "{} is a list, which a splat PLY {} does not hold",
                        property.name, element.name
                    ),
                ));
            }
            let bytes = scalar_bytes(&property.type_name).ok_or_else(|| {
                parse_error(
                    path,
                    format!(
                        "{} has the unknown type {}",
                        property.name, property.type_name
                    ),
                )
            })?;
            offsets.push(stride);
            stride += bytes;
        }
        Ok(Self {
            element,
            offsets,
            stride,
        })
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.element
            .properties
            .iter()
            .any(|property| property.name == name)
    }

    pub(crate) fn offsets_of(
        &self,
        path: &Path,
        names: &[String],
        accepted_types: [&str; 2],
    ) -> Result<Vec<usize>, IngestError> {
        let mut offsets = Vec::with_capacity(names.len());
        let mut missing = Vec::new();
        for name in names {
            let Some(index) = self
                .element
                .properties
                .iter()
                .position(|property| property.name == *name)
            else {
                missing.push(name.as_str());
                continue;
            };
            let type_name = &self.element.properties[index].type_name;
            if !accepted_types.contains(&type_name.as_str()) {
                return Err(parse_error(
                    path,
                    format!(
                        "{name} is {type_name}, where a splat PLY property is {}",
                        accepted_types[0]
                    ),
                ));
            }
            offsets.push(self.offsets[index]);
        }
        if missing.is_empty() {
            return Ok(offsets);
        }
        Err(parse_error(
            path,
            format!("the splat PLY has no {} property", missing.join(", ")),
        ))
    }
}

pub(crate) const FLOAT_TYPES: [&str; 2] = ["float", "float32"];

pub(crate) fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

pub(crate) struct HigherDegreeProperties {
    pub(crate) degree: u8,
    pub(crate) names: Vec<String>,
}

pub(crate) fn higher_degree_properties(
    path: &Path,
    element: &PlyElement,
) -> Result<HigherDegreeProperties, IngestError> {
    let count = element
        .properties
        .iter()
        .filter(|property| property.name.starts_with(HIGHER_DEGREE_PREFIX))
        .count();
    let degree = HIGHER_DEGREE_COEFFICIENT_COUNTS
        .iter()
        .position(|&accepted| accepted == count)
        .ok_or_else(|| {
            parse_error(
                path,
                format!(
                    "{count} {HIGHER_DEGREE_PREFIX} properties, where a splat PLY has 0, 9, 24 or 45"
                ),
            )
        })?;
    Ok(HigherDegreeProperties {
        degree: degree as u8,
        names: (0..count)
            .map(|property| format!("{HIGHER_DEGREE_PREFIX}{property}"))
            .collect(),
    })
}

pub(crate) fn spz_coefficient_index(property: usize, property_count: usize) -> usize {
    // 3dgs writes f_rest channel major, every red coefficient first
    let coefficients_per_channel = property_count / 3;
    let channel = property / coefficients_per_channel;
    property % coefficients_per_channel * 3 + channel
}

pub(crate) fn float_at(record: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(record[offset..offset + 4].try_into().expect("four bytes"))
}

pub(crate) fn read_record(
    path: &Path,
    reader: &mut impl Read,
    record: &mut [u8],
    splat_index: u64,
    splat_count: u64,
) -> Result<(), IngestError> {
    reader
        .read_exact(record)
        .map_err(|error| match error.kind() {
            ErrorKind::UnexpectedEof => parse_error(
                path,
                format!(
                    "the file ends at splat {splat_index} of the {splat_count} its header names"
                ),
            ),
            _ => IngestError::Io(error),
        })
}

pub(crate) fn pack(
    path: &Path,
    splat: &GaussianSplat,
    splat_index: u64,
) -> Result<PackedSplat, IngestError> {
    PackedSplat::pack(splat).ok_or_else(|| {
        parse_error(
            path,
            format!("splat {splat_index}: its rotation quaternion has no length"),
        )
    })
}

pub(crate) fn read(
    path: &Path,
    header: &PlyHeader,
    mut reader: BufReader<File>,
    maximum_splats: u64,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<SplatCollector, IngestError> {
    header.check_format(path)?;
    let vertex = header
        .element("vertex")
        .expect("a splat PLY is known by its vertex element");
    let layout = RecordLayout::new(path, vertex)?;
    let mut names = owned(&POSITION_PROPERTIES);
    names.extend(owned(&SPLAT_PROPERTIES));
    layout.offsets_of(path, &names, FLOAT_TYPES)?;
    if header.elements[0].name != "vertex" {
        return Err(parse_error(
            path,
            "the vertex element is not the first element",
        ));
    }
    let higher_degree = higher_degree_properties(path, vertex)?;
    names.extend(higher_degree.names);
    let offsets = layout.offsets_of(path, &names, FLOAT_TYPES)?;

    let splat_count = splat_count_within(path, vertex.count, maximum_splats)?;
    let mut collector = SplatCollector::new(output_dir, higher_degree.degree)?;
    let mut record = vec![0u8; layout.stride];
    let mut values = vec![0f32; names.len()];
    let read_splats = progress.steps(splat_count as usize);
    for splat_index in 0..splat_count {
        report_every_few_splats(&read_splats, splat_index)?;
        read_record(path, &mut reader, &mut record, splat_index, splat_count)?;
        for ((value, offset), name) in values.iter_mut().zip(&offsets).zip(&names) {
            *value = float_at(&record, *offset);
            // the spz library writes the logit of an opaque splat as infinity
            let is_opaque = name == OPACITY && *value == f32::INFINITY;
            if !value.is_finite() && !is_opaque {
                return Err(parse_error(
                    path,
                    format!("splat {splat_index}: {name} is {value}"),
                ));
            }
        }
        let (required, higher_degree_values) = values.split_at(REQUIRED_PROPERTY_COUNT);
        let mut higher_degree_coefficients = [0f32; MAXIMUM_HIGHER_DEGREE_COEFFICIENTS];
        for (property, value) in higher_degree_values.iter().enumerate() {
            let index = spz_coefficient_index(property, higher_degree_values.len());
            higher_degree_coefficients[index] = *value;
        }
        let &[
            x,
            y,
            z,
            dc_red,
            dc_green,
            dc_blue,
            opacity_logit,
            scale_0,
            scale_1,
            scale_2,
            rot_0,
            rot_1,
            rot_2,
            rot_3,
        ] = required
        else {
            unreachable!("fourteen required properties");
        };
        let splat = GaussianSplat {
            position: [x, y, z],
            log_scale: [scale_0, scale_1, scale_2],
            // 3dgs writes the quaternion scalar first, as rot_0
            rotation_xyzw: [rot_1, rot_2, rot_3, rot_0],
            opacity: 1.0 / (1.0 + (-opacity_logit).exp()),
            color_dc: [dc_red, dc_green, dc_blue],
            higher_degree_coefficients,
        };
        collector.push(&pack(path, &splat, splat_index)?)?;
    }
    Ok(collector)
}
