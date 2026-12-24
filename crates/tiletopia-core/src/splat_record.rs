use std::io;

// "NGSP" read as a little endian u32
pub const SPZ_MAGIC: u32 = 0x5053_474e;
pub const SPZ_HEADER_BYTES: usize = 16;
pub const SPZ_POSITION_BYTES: usize = 9;
// spz stores 0.15 times the dc coefficient, not the 0.282 times that gives colour
const SPZ_COLOR_SCALE: f32 = 0.15;
const SPHERICAL_HARMONIC_DEGREE_0: f32 = 0.282_094_8;
// spz stores a log scale as (log scale + 10) * 16 in one byte
const SPZ_LOG_SCALE_OFFSET: f32 = 10.0;
const SPZ_LOG_SCALE_STEPS: f32 = 16.0;
const ROTATION_COMPONENT_BITS: u32 = 9;
const LARGEST_ROTATION_MAGNITUDE: u32 = (1 << ROTATION_COMPONENT_BITS) - 1;

pub const HIGHER_DEGREE_COEFFICIENT_COUNTS: [usize; 4] = [0, 9, 24, 45];
pub const MAXIMUM_HIGHER_DEGREE_COEFFICIENTS: usize = HIGHER_DEGREE_COEFFICIENT_COUNTS[3];

const POSITION_BYTES: usize = 12;
const ALPHA_OFFSET: usize = 0;
const COLOR_OFFSET: usize = 1;
const SCALE_OFFSET: usize = 4;
const ROTATION_OFFSET: usize = 7;
const HIGHER_DEGREE_OFFSET: usize = 11;
const ATTRIBUTE_BYTES: usize = HIGHER_DEGREE_OFFSET + MAXIMUM_HIGHER_DEGREE_COEFFICIENTS;
// spz stores a zero coefficient as 128
const ZERO_COEFFICIENT: u8 = 128;

#[derive(Debug, Clone)]
pub struct GaussianSplat {
    pub position: [f32; 3],
    pub log_scale: [f32; 3],
    pub rotation_xyzw: [f32; 4],
    pub opacity: f32,
    pub color_dc: [f32; 3],
    // spz order: coefficient major, colour channel inner
    pub higher_degree_coefficients: [f32; MAXIMUM_HIGHER_DEGREE_COEFFICIENTS],
}

// the bytes spz 3 stores, in the order of its columns: alpha, colour, scale, rotation, spherical harmonics
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PackedSplat {
    pub position: [f32; 3],
    attributes: [u8; ATTRIBUTE_BYTES],
}

pub struct SpzAttributes<'a> {
    pub alpha: u8,
    pub color: [u8; 3],
    pub scale: [u8; 3],
    pub rotation: [u8; 4],
    pub higher_degree_coefficients: &'a [u8],
}

impl PackedSplat {
    pub fn pack(splat: &GaussianSplat) -> Option<Self> {
        let rotation = pack_rotation(splat.rotation_xyzw)?;
        Some(Self::from_spz(
            splat.position,
            SpzAttributes {
                alpha: to_byte(splat.opacity * 255.0),
                color: splat
                    .color_dc
                    .map(|dc| to_byte(dc * (SPZ_COLOR_SCALE * 255.0) + 0.5 * 255.0)),
                scale: splat
                    .log_scale
                    .map(|scale| to_byte((scale + SPZ_LOG_SCALE_OFFSET) * SPZ_LOG_SCALE_STEPS)),
                rotation,
                higher_degree_coefficients: &splat
                    .higher_degree_coefficients
                    .map(|coefficient| to_byte(coefficient * 128.0 + 128.0)),
            },
        ))
    }

    pub fn from_spz(position: [f32; 3], spz: SpzAttributes) -> Self {
        let mut attributes = [ZERO_COEFFICIENT; ATTRIBUTE_BYTES];
        attributes[ALPHA_OFFSET] = spz.alpha;
        attributes[COLOR_OFFSET..SCALE_OFFSET].copy_from_slice(&spz.color);
        attributes[SCALE_OFFSET..ROTATION_OFFSET].copy_from_slice(&spz.scale);
        attributes[ROTATION_OFFSET..HIGHER_DEGREE_OFFSET].copy_from_slice(&spz.rotation);
        attributes[HIGHER_DEGREE_OFFSET..][..spz.higher_degree_coefficients.len()]
            .copy_from_slice(spz.higher_degree_coefficients);
        Self {
            position,
            attributes,
        }
    }

    pub fn alpha(&self) -> u8 {
        self.attributes[ALPHA_OFFSET]
    }

    pub(crate) fn opacity(&self) -> f32 {
        f32::from(self.alpha()) / 255.0
    }

    pub(crate) fn color_dc(&self) -> [f32; 3] {
        [0, 1, 2].map(|channel| {
            (f32::from(self.attributes[COLOR_OFFSET + channel]) / 255.0 - 0.5) / SPZ_COLOR_SCALE
        })
    }

    pub(crate) fn display_color(&self) -> [f32; 3] {
        self.color_dc()
            .map(|dc| 0.5 + SPHERICAL_HARMONIC_DEGREE_0 * dc)
    }

    pub(crate) fn linear_scale(&self) -> [f64; 3] {
        [0, 1, 2].map(|axis| {
            let steps = f64::from(self.attributes[SCALE_OFFSET + axis]);
            (steps / f64::from(SPZ_LOG_SCALE_STEPS) - f64::from(SPZ_LOG_SCALE_OFFSET)).exp()
        })
    }

    pub(crate) fn rotation_xyzw(&self) -> [f64; 4] {
        unpack_rotation(
            self.attributes[ROTATION_OFFSET..HIGHER_DEGREE_OFFSET]
                .try_into()
                .expect("four bytes"),
        )
    }

    pub(crate) fn higher_degree_coefficients(&self) -> impl Iterator<Item = f32> {
        self.attributes[HIGHER_DEGREE_OFFSET..]
            .iter()
            .map(|&byte| (f32::from(byte) - 128.0) / 128.0)
    }

    pub(crate) fn write_to(&self, degree: u8, output: &mut Vec<u8>) {
        for coordinate in self.position {
            output.extend_from_slice(&coordinate.to_le_bytes());
        }
        output.extend_from_slice(&self.attributes[..attribute_bytes(degree)]);
    }

    pub(crate) fn read_from(record: &[u8]) -> Self {
        let (position, stored_attributes) = record.split_at(POSITION_BYTES);
        let mut attributes = [ZERO_COEFFICIENT; ATTRIBUTE_BYTES];
        attributes[..stored_attributes.len()].copy_from_slice(stored_attributes);
        Self {
            position: [0, 4, 8].map(|start| {
                f32::from_le_bytes(position[start..start + 4].try_into().expect("four bytes"))
            }),
            attributes,
        }
    }
}

fn attribute_bytes(degree: u8) -> usize {
    HIGHER_DEGREE_OFFSET + HIGHER_DEGREE_COEFFICIENT_COUNTS[usize::from(degree)]
}

pub(crate) fn record_bytes(degree: u8) -> usize {
    POSITION_BYTES + attribute_bytes(degree)
}

pub(crate) fn write_spz_columns(splats: &[PackedSplat], degree: u8, output: &mut Vec<u8>) {
    let columns = [
        ALPHA_OFFSET..COLOR_OFFSET,
        COLOR_OFFSET..SCALE_OFFSET,
        SCALE_OFFSET..ROTATION_OFFSET,
        ROTATION_OFFSET..HIGHER_DEGREE_OFFSET,
        HIGHER_DEGREE_OFFSET..attribute_bytes(degree),
    ];
    for column in columns {
        for splat in splats {
            output.extend_from_slice(&splat.attributes[column.clone()]);
        }
    }
}

pub fn check_degree(degree: u8) -> io::Result<()> {
    if usize::from(degree) < HIGHER_DEGREE_COEFFICIENT_COUNTS.len() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("spherical harmonics degree {degree}: splat tiles hold degrees 0 to 3"),
    ))
}

fn to_byte(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

pub fn pack_rotation(rotation_xyzw: [f32; 4]) -> Option<[u8; 4]> {
    let length = rotation_xyzw.iter().map(|c| c * c).sum::<f32>().sqrt();
    if !length.is_normal() {
        return None;
    }
    let quaternion = rotation_xyzw.map(|c| c / length);
    let largest = (0..4)
        .max_by(|&a, &b| quaternion[a].abs().total_cmp(&quaternion[b].abs()))
        .expect("four components");
    // q and -q are the same rotation
    let negate = quaternion[largest] < 0.0;
    let mut packed = largest as u32;
    for (component, value) in quaternion.iter().enumerate() {
        if component == largest {
            continue;
        }
        let sign = u32::from((*value < 0.0) != negate);
        // the three smaller components of a unit quaternion are at most one over root two
        let magnitude = ((LARGEST_ROTATION_MAGNITUDE as f32)
            * (value.abs() / std::f32::consts::FRAC_1_SQRT_2)
            + 0.5) as u32;
        packed = (packed << (ROTATION_COMPONENT_BITS + 1))
            | (sign << ROTATION_COMPONENT_BITS)
            | magnitude.min(LARGEST_ROTATION_MAGNITUDE);
    }
    Some(packed.to_le_bytes())
}

fn unpack_rotation(bytes: [u8; 4]) -> [f64; 4] {
    let mut packed = u32::from_le_bytes(bytes);
    let largest = (packed >> 30) as usize;
    let mut rotation = [0.0; 4];
    let mut sum_of_squares = 0.0;
    for component in (0..4).rev().filter(|&component| component != largest) {
        let magnitude = f64::from(packed & LARGEST_ROTATION_MAGNITUDE)
            / f64::from(LARGEST_ROTATION_MAGNITUDE)
            * std::f64::consts::FRAC_1_SQRT_2;
        let is_negative = (packed >> ROTATION_COMPONENT_BITS) & 1 == 1;
        rotation[component] = if is_negative { -magnitude } else { magnitude };
        sum_of_squares += magnitude * magnitude;
        packed >>= ROTATION_COMPONENT_BITS + 1;
    }
    rotation[largest] = (1.0 - sum_of_squares).max(0.0).sqrt();
    rotation
}
