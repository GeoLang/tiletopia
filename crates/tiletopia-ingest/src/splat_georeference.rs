use crate::splat_reader::{AxisDirections, on_axes};
use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};

// https://github.com/nianticlabs/spz/blob/467602e5fb483717f1b83a7cc3b63a11d1f1b6ab/extensions/README.md
pub(crate) const GEOREFERENCE_EXTENSION: u32 = 0x4e53_0001;
const FIXED_BYTES: usize = 76;
const RECORD_VERSION: u8 = 1;
const AUTHORITY_AND_CODE: u8 = 0;
const UNIT_QUATERNION_TOLERANCE: f64 = 1e-6;
const WGS84_GEOCENTRIC_EPSG: u32 = 4978;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Georeference {
    crs: String,
    origin: [f64; 3],
    rotation_xyzw: [f64; 4],
    scale: f64,
}

impl Georeference {
    pub(crate) fn parse(payload: &[u8]) -> Result<Self, String> {
        let Some((fixed, following)) = payload.split_at_checked(FIXED_BYTES) else {
            return Err(format!(
                "its georeference has {} bytes and a whole one has at least {FIXED_BYTES}",
                payload.len()
            ));
        };
        let number = |offset: usize| {
            f64::from_le_bytes(fixed[offset..offset + 8].try_into().expect("eight bytes"))
        };
        if fixed[0] != RECORD_VERSION {
            return Err(format!(
                "its georeference is version {}, and version {RECORD_VERSION} is read",
                fixed[0]
            ));
        }
        if (fixed[1] >> 1) & 3 != AUTHORITY_AND_CODE {
            return Err(
                "its georeference defines a CRS of its own, and a code such as EPSG:4978 is read"
                    .to_string(),
            );
        }
        let crs_length = usize::from(u16::from_le_bytes([fixed[2], fixed[3]]));
        let crs = following
            .get(..crs_length)
            .filter(|crs| !crs.is_empty() && crs.iter().all(u8::is_ascii_graphic))
            .ok_or("its georeference names no CRS")?;
        let georeference = Self {
            crs: String::from_utf8_lossy(crs).into_owned(),
            origin: [4, 12, 20].map(number),
            rotation_xyzw: [28, 36, 44, 52].map(number),
            scale: number(60),
        };
        let rotation_length = georeference
            .rotation_xyzw
            .iter()
            .map(|part| part * part)
            .sum::<f64>()
            .sqrt();
        let is_valid = georeference.origin.iter().all(|part| part.is_finite())
            && (rotation_length - 1.0).abs() <= UNIT_QUATERNION_TOLERANCE
            && georeference.scale.is_finite()
            && georeference.scale > 0.0;
        if !is_valid {
            return Err(
                "its georeference has an origin, rotation or scale that is no similarity transform"
                    .to_string(),
            );
        }
        Ok(georeference)
    }

    pub(crate) fn to_ecef(&self, stored_axes: AxisDirections) -> Result<[f64; 16], String> {
        let unusable =
            |reason: &str| format!("its georeference is in the CRS {}, {reason}", self.crs);
        let code: u32 = self
            .crs
            .strip_prefix("EPSG:")
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| unusable("which is no EPSG code"))?;
        let crs = CrsDef::Epsg(code);
        let is_geocentric = crs
            .is_geocentric()
            .map_err(|error| unusable(&format!("which cannot be read ({error})")))?;
        if !is_geocentric {
            return Err(unusable("which is not geocentric"));
        }
        let [x, y, z] = self.origin;
        let origin = Transformer::new(crs, CrsDef::Epsg(WGS84_GEOCENTRIC_EPSG))
            .transform(Coord3D { x, y, z })
            .map_err(|error| unusable(&format!("which has no way to WGS 84 ({error})")))?;

        let [x, y, z, w] = self.rotation_xyzw;
        let right = [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y + z * w),
            2.0 * (x * z - y * w),
        ]
        .map(|part| part * self.scale);
        let up = [
            2.0 * (x * y - z * w),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z + x * w),
        ]
        .map(|part| part * self.scale);
        let back = [
            2.0 * (x * z + y * w),
            2.0 * (y * z - x * w),
            1.0 - 2.0 * (x * x + y * y),
        ]
        .map(|part| part * self.scale);
        // stored_axes are east, north and up of a level capture, whose right, up and back are east, up and south
        let frame = [
            right[0], right[1], right[2], 0.0, -back[0], -back[1], -back[2], 0.0, up[0], up[1],
            up[2], 0.0, origin.x, origin.y, origin.z, 1.0,
        ];
        Ok(on_axes(&frame, stored_axes))
    }
}
