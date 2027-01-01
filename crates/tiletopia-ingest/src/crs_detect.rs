//! CRS detection and auto-reprojection for ingested geospatial data.
//!
//! Detects coordinate reference systems from LAS VLRs, GeoTIFF tags,
//! and .prj sidecar files, then reprojects to WGS84 when needed.

use crate::{IngestError, las_reader};
use std::path::Path;
use tiletopia_core::crs::{Coord3D, CrsDef, PointCloudRoute, ReprojError, Transformer};
use tiletopia_core::height_axis::HeightAxis;
use tiletopia_core::spatial::GeodeticPosition;

pub(crate) const WGS84_GEODETIC_EPSG: u32 = 4326;
pub const WGS84_GEOGRAPHIC_3D_EPSG: u32 = 4979;
pub(crate) const EARTH_CENTERED_EARTH_FIXED_EPSG: u32 = 4978;

/// Detected coordinate reference system.
#[derive(Debug, Clone, PartialEq)]
pub enum DetectedCrs {
    /// EPSG:4326 (lon/lat/height)
    Wgs84,
    /// EPSG:4978 (X/Y/Z)
    Ecef,
    /// EPSG:326XX or 327XX
    Utm {
        zone: u32,
        north: bool,
    },
    /// Any other EPSG code
    Epsg(u32),
    WellKnownText(String),
    ProjString(String),
    EastNorthUp(GeodeticPosition),
    /// Could not determine CRS
    Unknown,
}

impl DetectedCrs {
    pub fn to_epsg(&self) -> Option<u32> {
        match self {
            Self::Wgs84 => Some(4326),
            Self::Ecef => Some(4978),
            Self::Utm { zone, north } => {
                if *north {
                    Some(32600 + zone)
                } else {
                    Some(32700 + zone)
                }
            }
            Self::Epsg(code) => Some(*code),
            Self::WellKnownText(_) | Self::ProjString(_) | Self::EastNorthUp(_) | Self::Unknown => {
                None
            }
        }
    }

    pub fn definition(&self) -> Option<CrsDef> {
        match self {
            Self::WellKnownText(text) => Some(CrsDef::Wkt(text.clone())),
            Self::ProjString(text) => Some(CrsDef::Proj(text.clone())),
            _ => self.to_epsg().map(CrsDef::Epsg),
        }
    }
}

impl From<CrsDef> for DetectedCrs {
    fn from(definition: CrsDef) -> Self {
        match definition {
            CrsDef::Epsg(code) => classify_epsg(code),
            CrsDef::Proj(text) => Self::ProjString(text),
            CrsDef::Wkt(text) => Self::WellKnownText(text),
        }
    }
}

const EPSG_PREFIX: &str = "EPSG:";

pub fn parse_epsg_code(text: &str) -> Option<u32> {
    let text = text.trim();
    let code = match text.get(..EPSG_PREFIX.len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case(EPSG_PREFIX) => &text[EPSG_PREFIX.len()..],
        _ => text,
    };
    code.parse().ok()
}

pub fn parse_crs_definition(text: &str) -> Result<CrsDef, String> {
    const MOST_NAMED_CHARACTERS: usize = 80;
    let text = text.trim();
    let named = || {
        let start: String = text.chars().take(MOST_NAMED_CHARACTERS).collect();
        if start.len() < text.len() {
            format!("{start}...")
        } else {
            start
        }
    };
    let epsg_codes = text.get(..EPSG_PREFIX.len()).map_or(text, |prefix| {
        if prefix.eq_ignore_ascii_case(EPSG_PREFIX) {
            &text[EPSG_PREFIX.len()..]
        } else {
            text
        }
    });
    let has_horizontal_and_vertical_code =
        epsg_codes
            .split_once('+')
            .is_some_and(|(horizontal, vertical)| {
                horizontal.parse::<u32>().is_ok() && vertical.parse::<u32>().is_ok()
            });
    let crs = if let Some(code) = parse_epsg_code(text) {
        CrsDef::Epsg(code)
    } else if has_horizontal_and_vertical_code {
        // projicio takes EPSG:horizontal+vertical as a definition
        CrsDef::Proj(format!("{EPSG_PREFIX}{epsg_codes}"))
    } else if text.starts_with('+') {
        CrsDef::Proj(text.to_string())
    } else if text.contains('[') {
        CrsDef::Wkt(text.to_string())
    } else {
        return Err(format!(
            "{}: expected an EPSG code such as EPSG:32632, WKT, or a PROJ string that starts with +",
            named()
        ));
    };
    Transformer::new(crs.clone(), CrsDef::Epsg(WGS84_GEOGRAPHIC_3D_EPSG))
        .route()
        .map_err(|error| format!("{} cannot be converted to WGS 84: {error}", named()))?;
    Ok(crs)
}

pub struct SrsNameCrs {
    pub crs: CrsDef,
    pub latitude_comes_first: bool,
}

pub fn crs_of_srs_name(srs_name: &str) -> Result<SrsNameCrs, String> {
    // AdV, the German surveying authorities, names its zones with no EPSG code
    const ADV_ZONES: [(&str, u32); 3] = [
        ("ETRS89_UTM31", 25831),
        ("ETRS89_UTM32", 25832),
        ("ETRS89_UTM33", 25833),
    ];
    let srs_name = srs_name.trim();
    let is_short_name = parse_epsg_code(srs_name);
    // compound URNs list the horizontal CRS first, then the vertical one after a comma
    let horizontal = srs_name
        .split(',')
        .find(|part| part.contains("EPSG") || part.contains("epsg"));
    let from_epsg = horizontal.and_then(|name| {
        let after = &name[name.to_ascii_lowercase().find("epsg")? + "epsg".len()..];
        after
            .rsplit([':', '/', '#'])
            .find_map(|part| part.parse().ok())
    });
    let from_adv = ADV_ZONES
        .iter()
        .find(|(zone, _)| srs_name.contains(zone))
        .map(|(_, code)| *code);
    let code = is_short_name
        .or(from_epsg)
        .or(from_adv)
        .ok_or("no EPSG code was found in it")?;
    let crs = CrsDef::Epsg(code);
    let is_geographic = crs
        .axis_units()
        .map_err(|error| error.to_string())?
        .metres_per_projected_unit
        .is_none();
    Ok(SrsNameCrs {
        crs,
        // OGC URNs and URLs keep the axis order of EPSG, and every geographic CRS there starts with latitude
        latitude_comes_first: is_geographic && is_short_name.is_none(),
    })
}

/// Classify an EPSG code into a DetectedCrs variant.
fn classify_epsg(code: u32) -> DetectedCrs {
    match code {
        4326 => DetectedCrs::Wgs84,
        4978 => DetectedCrs::Ecef,
        c if (32601..=32660).contains(&c) => DetectedCrs::Utm {
            zone: c - 32600,
            north: true,
        },
        c if (32701..=32760).contains(&c) => DetectedCrs::Utm {
            zone: c - 32700,
            north: false,
        },
        c => DetectedCrs::Epsg(c),
    }
}

pub fn point_cloud_route_to_ecef(source: CrsDef) -> Result<PointCloudRoute, ReprojError> {
    PointCloudRoute::new(source, CrsDef::Epsg(EARTH_CENTERED_EARTH_FIXED_EPSG))
}

pub(crate) fn route_to_ecef(system: &DetectedCrs) -> Option<Result<PointCloudRoute, ReprojError>> {
    if let DetectedCrs::EastNorthUp(origin) = system {
        return Some(Ok(PointCloudRoute::from_east_north_up(origin)));
    }
    system.definition().map(point_cloud_route_to_ecef)
}

const LOCAL_WKT_KEYWORDS: [&str; 3] = ["LOCAL_CS", "ENGCRS", "ENGINEERINGCRS"];

fn well_known_text_crs(text: &str) -> Option<DetectedCrs> {
    let text = text.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    let keyword = text.split(['[', '(']).next()?.trim_end();
    if keyword.is_empty()
        || LOCAL_WKT_KEYWORDS
            .iter()
            .any(|local| keyword.eq_ignore_ascii_case(local))
    {
        return None;
    }
    Some(DetectedCrs::WellKnownText(text.to_string()))
}

/// Detect CRS from a LAS file's VLR records.
///
/// Reads the WKT record when the header says the CRS is WKT, otherwise the
/// GeoKeyDirectoryTag VLR (user_id "LASF_Projection", record_id 34735).
pub fn detect_crs_from_las(path: &Path) -> DetectedCrs {
    match las_reader::open(path) {
        Ok(reader) => detect_crs_from_las_header(reader.header()),
        Err(_) => DetectedCrs::Unknown,
    }
}

pub fn detect_crs_from_las_header(header: &las::Header) -> DetectedCrs {
    if header.has_wkt_crs()
        && let Some(text) = header.get_wkt_crs_bytes()
        && let Some(crs) = well_known_text_crs(&String::from_utf8_lossy(text))
    {
        return crs;
    }

    for vlr in header.vlrs() {
        if vlr.user_id == "LASF_Projection" && vlr.record_id == 34735 {
            return parse_geo_key_directory(&vlr.data);
        }
    }

    DetectedCrs::Unknown
}

// GeoTIFF key 32767 means the CRS is defined in the file and has no EPSG code
const USER_DEFINED_GEO_KEY: u16 = 32767;

pub fn geo_key(keys: &[u16], id: u16) -> Option<u16> {
    let (entries, _) = keys.get(4..)?.as_chunks::<4>();
    entries
        .iter()
        .find(|entry| entry[0] == id && entry[1] == 0)
        .map(|entry| entry[3])
}

pub fn geo_keys_epsg(keys: &[u16]) -> Option<u32> {
    let projected = geo_key(keys, 3072);
    let geographic = geo_key(keys, 2048);
    let code = match geo_key(keys, 1024) {
        Some(2) => geographic,
        _ => projected.or(geographic),
    }?;
    (code != 0 && code != USER_DEFINED_GEO_KEY).then_some(u32::from(code))
}

fn numbers_of_geo_keys(data: &[u8]) -> Vec<u16> {
    let (pairs, _) = data.as_chunks::<2>();
    pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect()
}

fn parse_geo_key_directory(data: &[u8]) -> DetectedCrs {
    geo_keys_epsg(&numbers_of_geo_keys(data)).map_or(DetectedCrs::Unknown, classify_epsg)
}

pub fn detect_crs_from_geotiff(path: &Path) -> DetectedCrs {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return DetectedCrs::Unknown,
    };
    let reader = std::io::BufReader::new(file);

    let mut decoder = match tiff::decoder::Decoder::new(reader) {
        Ok(d) => d,
        Err(_) => return DetectedCrs::Unknown,
    };

    if let Ok(keys) = decoder.get_tag_u16_vec(tiff::tags::Tag::GeoKeyDirectoryTag)
        && let Some(code) = geo_keys_epsg(&keys)
    {
        return classify_epsg(code);
    }

    DetectedCrs::Unknown
}

pub fn detect_crs_from_prj(path: &Path) -> DetectedCrs {
    std::fs::read_to_string(path.with_extension("prj"))
        .ok()
        .and_then(|text| well_known_text_crs(&text))
        .unwrap_or(DetectedCrs::Unknown)
}

fn height_axis_of_geotiff_keys(path: &Path) -> Result<Option<HeightAxis>, IngestError> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut decoder = tiff::decoder::Decoder::new(file)
        .map_err(|error| IngestError::ParseError(format!("TIFF decode error: {error}")))?;
    let Ok(keys) = decoder.get_tag_u16_vec(tiff::tags::Tag::GeoKeyDirectoryTag) else {
        return Ok(None);
    };
    let ascii_parameters = decoder
        .get_tag_ascii_string(tiff::tags::Tag::GeoAsciiParamsTag)
        .unwrap_or_default();
    Ok(HeightAxis::from_geo_keys(&keys, &ascii_parameters)?)
}

pub fn height_axis_of_las_keys(path: &Path) -> Result<Option<HeightAxis>, IngestError> {
    const GEO_KEY_DIRECTORY: u16 = 34735;
    const ASCII_PARAMETERS: u16 = 34737;
    let reader = las_reader::open(path)?;
    let record = |id: u16| {
        reader
            .header()
            .all_vlrs()
            .find(|record| record.user_id == "LASF_Projection" && record.record_id == id)
    };
    let Some(directory) = record(GEO_KEY_DIRECTORY) else {
        return Ok(None);
    };
    let ascii_parameters = record(ASCII_PARAMETERS)
        .map(|record| String::from_utf8_lossy(&record.data).into_owned())
        .unwrap_or_default();
    Ok(HeightAxis::from_geo_keys(
        &numbers_of_geo_keys(&directory.data),
        &ascii_parameters,
    )?)
}

fn height_axis_of_prj(path: &Path) -> Result<Option<HeightAxis>, IngestError> {
    let Some(prj) = ["prj", "PRJ"]
        .map(|extension| path.with_extension(extension))
        .into_iter()
        .find(|prj| prj.is_file())
    else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&std::fs::read(prj)?).into_owned();
    // VERT_CS, VERTCS and VERTCRS are how the dialects of WKT write a vertical CRS
    if !text.to_ascii_uppercase().contains("VERT") {
        return Ok(None);
    }
    Ok(HeightAxis::of(&CrsDef::Wkt(text.trim().to_string()))?)
}

pub fn height_axis_of_geotiff(
    path: &Path,
    source_epsg: u32,
) -> Result<Option<HeightAxis>, IngestError> {
    if let Some(axis) = height_axis_of_geotiff_keys(path)? {
        return Ok(Some(axis));
    }
    if let Some(axis) = HeightAxis::of(&CrsDef::Epsg(source_epsg))? {
        return Ok(Some(axis));
    }
    height_axis_of_prj(path)
}

/// Attempt to detect CRS for any file (tries all methods).
pub fn detect_crs(path: &Path) -> DetectedCrs {
    match crate::lowercase_extension(path).as_deref() {
        Some("las" | "laz") => {
            let crs = detect_crs_from_las(path);
            if matches!(crs, DetectedCrs::Unknown) {
                detect_crs_from_prj(path)
            } else {
                crs
            }
        }
        Some("tif" | "tiff") => {
            let crs = detect_crs_from_geotiff(path);
            if matches!(crs, DetectedCrs::Unknown) {
                detect_crs_from_prj(path)
            } else {
                crs
            }
        }
        _ => detect_crs_from_prj(path),
    }
}

pub fn reproject_to_ecef(points: &mut [[f64; 3]], source: CrsDef) -> Result<(), ReprojError> {
    // projicio takes the z of a 2D source CRS as the ellipsoidal height
    let route = Transformer::new(source, CrsDef::Epsg(EARTH_CENTERED_EARTH_FIXED_EPSG)).route()?;
    for point in points {
        let [x, y, z] = *point;
        let Coord3D { x, y, z } = route.apply(Coord3D { x, y, z })?;
        *point = [x, y, z];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_epsg_code_takes_a_bare_or_prefixed_code() {
        assert_eq!(parse_epsg_code("EPSG:32632"), Some(32632));
        assert_eq!(parse_epsg_code("epsg:32632"), Some(32632));
        assert_eq!(parse_epsg_code(" 32632 "), Some(32632));
        assert_eq!(parse_epsg_code("utm32"), None);
    }

    #[test]
    fn crs_definitions_are_codes_wkt_or_proj_strings() {
        assert_eq!(
            parse_crs_definition(" epsg:32632 "),
            Ok(CrsDef::Epsg(32632))
        );
        assert_eq!(
            parse_crs_definition("EPSG:28355+5773"),
            Ok(CrsDef::Proj("EPSG:28355+5773".to_string()))
        );
        let utm = "+proj=utm +zone=32 +datum=WGS84 +units=m";
        assert_eq!(parse_crs_definition(utm), Ok(CrsDef::Proj(utm.to_string())));
        let wkt = r#"PROJCS["UTM 32N",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1]]"#;
        assert_eq!(parse_crs_definition(wkt), Ok(CrsDef::Wkt(wkt.to_string())));
        let origin = Coord3D {
            x: 600_000.0,
            y: 5_300_000.0,
            z: 20.0,
        };
        let expected = Transformer::new(CrsDef::Epsg(32632), CrsDef::Epsg(4979))
            .transform(origin)
            .unwrap();
        for definition in [utm, wkt] {
            let placed = Transformer::new(
                parse_crs_definition(definition).unwrap(),
                CrsDef::Epsg(4979),
            )
            .transform(origin)
            .unwrap();
            assert!((placed.x - expected.x).abs() < 1e-9, "{placed:?}");
            assert!((placed.y - expected.y).abs() < 1e-9, "{placed:?}");
            assert_eq!(placed.z, 20.0);
        }
        for refused in [
            "utm32",
            "EPSG:999999",
            "+proj=nonsense",
            "PROJCS[\"cut off\"",
        ] {
            assert!(parse_crs_definition(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn srs_names_of_city_models_give_their_horizontal_crs_and_axis_order() {
        for (srs_name, code, latitude_comes_first) in [
            ("EPSG:25832", 25832, false),
            ("EPSG:4326", 4326, false),
            ("urn:ogc:def:crs:EPSG::4979", 4979, true),
            ("urn:ogc:def:crs:EPSG:6.12:28992", 28992, false),
            (
                "urn:ogc:def:crs,crs:EPSG::25833,crs:EPSG::5783",
                25833,
                false,
            ),
            ("http://www.opengis.net/def/crs/EPSG/0/6697", 6697, true),
            (
                "http://www.opengis.net/gml/srs/epsg.xml#31467",
                31467,
                false,
            ),
            ("urn:adv:crs:ETRS89_UTM32*DE_DHHN2016_NH", 25832, false),
        ] {
            let named = crs_of_srs_name(srs_name).unwrap();
            assert_eq!(named.crs, CrsDef::Epsg(code), "{srs_name}");
            assert_eq!(
                named.latitude_comes_first, latitude_comes_first,
                "{srs_name}"
            );
        }
        assert!(crs_of_srs_name("urn:local:site").is_err());
    }

    #[test]
    fn classify_wgs84() {
        assert!(matches!(classify_epsg(4326), DetectedCrs::Wgs84));
    }

    #[test]
    fn classify_ecef() {
        assert!(matches!(classify_epsg(4978), DetectedCrs::Ecef));
    }

    #[test]
    fn classify_utm_north() {
        match classify_epsg(32632) {
            DetectedCrs::Utm { zone, north } => {
                assert_eq!(zone, 32);
                assert!(north);
            }
            other => panic!("expected UTM, got {other:?}"),
        }
    }

    #[test]
    fn classify_utm_south() {
        match classify_epsg(32755) {
            DetectedCrs::Utm { zone, north } => {
                assert_eq!(zone, 55);
                assert!(!north);
            }
            other => panic!("expected UTM, got {other:?}"),
        }
    }

    #[test]
    fn parse_geo_key_directory_projected() {
        // Simulate a GeoKeyDirectoryTag VLR with ProjectedCSTypeGeoKey = 32632
        let mut data = Vec::new();
        let push_u16 = |v: &mut Vec<u8>, val: u16| v.extend_from_slice(&val.to_le_bytes());

        // Header: version=1, revision=1, minor=0, numKeys=1
        push_u16(&mut data, 1);
        push_u16(&mut data, 1);
        push_u16(&mut data, 0);
        push_u16(&mut data, 1);

        // Key: ProjectedCSTypeGeoKey(3072), tiffTagLocation=0, count=1, value=32632
        push_u16(&mut data, 3072);
        push_u16(&mut data, 0);
        push_u16(&mut data, 1);
        push_u16(&mut data, 32632);

        match parse_geo_key_directory(&data) {
            DetectedCrs::Utm { zone, north } => {
                assert_eq!(zone, 32);
                assert!(north);
            }
            other => panic!("expected UTM zone 32N, got {other:?}"),
        }
    }

    #[test]
    fn parse_geo_key_directory_geographic() {
        let mut data = Vec::new();
        let push_u16 = |v: &mut Vec<u8>, val: u16| v.extend_from_slice(&val.to_le_bytes());

        push_u16(&mut data, 1);
        push_u16(&mut data, 1);
        push_u16(&mut data, 0);
        push_u16(&mut data, 1);

        // GeographicTypeGeoKey(2048) = 4326
        push_u16(&mut data, 2048);
        push_u16(&mut data, 0);
        push_u16(&mut data, 1);
        push_u16(&mut data, 4326);

        assert!(matches!(parse_geo_key_directory(&data), DetectedCrs::Wgs84));
    }

    #[test]
    fn user_defined_geo_keys_have_no_epsg_code() {
        let projected_user_defined = [1, 1, 0, 2, 1024, 0, 1, 1, 3072, 0, 1, USER_DEFINED_GEO_KEY];
        assert_eq!(geo_keys_epsg(&projected_user_defined), None);
        let utm = [1, 1, 0, 2, 1024, 0, 1, 1, 3072, 0, 1, 32632];
        assert_eq!(geo_keys_epsg(&utm), Some(32632));
        let geographic = [1, 1, 0, 2, 1024, 0, 1, 2, 2048, 0, 1, 4326];
        assert_eq!(geo_keys_epsg(&geographic), Some(4326));
    }

    // NAD83 and NAD83 / UTM zone 18N, in the id order GeoTIFF requires
    const GEOGRAPHIC_AND_PROJECTED_KEYS: [u16; 16] = [
        1, 1, 0, 3, 1024, 0, 1, 1, 2048, 0, 1, 4269, 3072, 0, 1, 26918,
    ];

    #[test]
    fn a_las_file_with_geographic_and_projected_keys_is_projected() {
        let mut builder = las::Builder::new(Default::default()).unwrap();
        builder.vlrs.push(las::Vlr {
            user_id: "LASF_Projection".to_string(),
            record_id: 34735,
            description: String::new(),
            data: GEOGRAPHIC_AND_PROJECTED_KEYS
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        });
        let header = builder.into_header().unwrap();

        assert_eq!(
            detect_crs_from_las_header(&header),
            DetectedCrs::Epsg(26918)
        );
    }

    #[test]
    fn the_height_axis_of_a_las_file_comes_from_its_vertical_keys() {
        let axis_of = |keys: &[u16]| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scan.las");
            let mut builder = las::Builder::from((1, 2));
            builder.vlrs.push(las::Vlr {
                user_id: "LASF_Projection".to_string(),
                record_id: 34735,
                description: String::new(),
                data: keys.iter().flat_map(|value| value.to_le_bytes()).collect(),
            });
            let header = builder.into_header().unwrap();
            let mut writer = las::Writer::from_path(&path, header).unwrap();
            writer.write_point(Default::default()).unwrap();
            writer.close().unwrap();
            height_axis_of_las_keys(&path).unwrap()
        };
        assert!(axis_of(&GEOGRAPHIC_AND_PROJECTED_KEYS).is_none());
        // NAVD88 height in US survey feet
        let navd88 = axis_of(&[1, 1, 0, 2, 3072, 0, 1, 26918, 4096, 0, 1, 6360]).unwrap();
        assert!((navd88.metres_per_unit - 0.304_800_6).abs() < 1e-7);
        assert_eq!(navd88.vertical_crs_name(), Some("NAVD88 height (ftUS)"));
    }

    #[test]
    fn a_geotiff_with_geographic_and_projected_keys_is_projected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        let file = std::fs::File::create(&path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(file).unwrap();
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(1, 1)
            .unwrap();
        image
            .encoder()
            .write_tag(
                tiff::tags::Tag::GeoKeyDirectoryTag,
                &GEOGRAPHIC_AND_PROJECTED_KEYS[..],
            )
            .unwrap();
        image.write_data(&[1.0f32]).unwrap();

        assert_eq!(detect_crs_from_geotiff(&path), DetectedCrs::Epsg(26918));
    }

    const ECEF_TOLERANCE_METRES: f64 = 1e-3;

    fn assert_ecef_near(got: [f64; 3], expected: [f64; 3]) {
        assert!(
            got.iter()
                .zip(expected)
                .all(|(value, wanted)| (value - wanted).abs() < ECEF_TOLERANCE_METRES),
            "{got:?} is not {expected:?}"
        );
    }

    #[test]
    fn a_las_file_tagged_wgs84_3d_reaches_ecef_with_its_heights_as_cs2cs() {
        const GEOGRAPHIC_TYPE_GEO_KEY: u16 = 2048;
        const LAS_GEO_KEY_DIRECTORY_RECORD_ID: u16 = 34735;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        let mut builder = las::Builder::new(Default::default()).unwrap();
        builder.version = las::Version::new(1, 2);
        let scaled = |scale| las::Transform { scale, offset: 0.0 };
        builder.transforms = las::Vector {
            x: scaled(1e-7),
            y: scaled(1e-7),
            z: scaled(0.001),
        };
        builder.vlrs.push(las::Vlr {
            user_id: "LASF_Projection".to_string(),
            record_id: LAS_GEO_KEY_DIRECTORY_RECORD_ID,
            description: String::new(),
            data: [1, 1, 0, 1, GEOGRAPHIC_TYPE_GEO_KEY, 0, 1, 4979]
                .iter()
                .flat_map(|value: &u16| value.to_le_bytes())
                .collect(),
        });
        let mut writer = las::Writer::from_path(&path, builder.into_header().unwrap()).unwrap();
        writer
            .write_point(las::Point {
                x: 3.72,
                y: 51.05,
                z: 45.5,
                ..Default::default()
            })
            .unwrap();
        writer.close().unwrap();

        let scan = crate::read_located_point_cloud(&path, None, u64::MAX).unwrap();

        // echo 51.05 3.72 45.5 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:4979 EPSG:4978
        assert_ecef_near(
            scan.earth_position(&scan.cloud.points()[0]).unwrap(),
            [
                4_009_269.671_293_989,
                260_673.222_825_159,
                4_937_078.674_223_913,
            ],
        );
    }

    const OREGON_FEET_WKT: &str = r#"COMPD_CS["NAD83 / Oregon GIC Lambert (ft) + NAVD88 height (ftUS)",PROJCS["NAD83 / Oregon GIC Lambert (ft)",GEOGCS["NAD83",DATUM["North_American_Datum_1983",SPHEROID["GRS 1980",6378137,298.257222101,AUTHORITY["EPSG","7019"]],AUTHORITY["EPSG","6269"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4269"]],PROJECTION["Lambert_Conformal_Conic_2SP"],PARAMETER["latitude_of_origin",41.75],PARAMETER["central_meridian",-120.5],PARAMETER["standard_parallel_1",43],PARAMETER["standard_parallel_2",45.5],PARAMETER["false_easting",1312335.958],PARAMETER["false_northing",0],UNIT["foot",0.3048,AUTHORITY["EPSG","9002"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],AUTHORITY["EPSG","2992"]],VERT_CS["NAVD88 height (ftUS)",VERT_DATUM["North American Vertical Datum 1988",2005,AUTHORITY["EPSG","5103"]],UNIT["US survey foot",0.304800609601219,AUTHORITY["EPSG","9003"]],AXIS["Gravity-related height",UP],AUTHORITY["EPSG","6360"]]]"#;

    fn write_las_with_well_known_text(path: &Path, text: &str, point: [f64; 3]) {
        let mut builder = las::Builder::new(Default::default()).unwrap();
        builder.version = las::Version::new(1, 4);
        builder.point_format = las::point::Format::new(6).unwrap();
        let millimetres = las::Transform {
            scale: 0.001,
            offset: 0.0,
        };
        builder.transforms = las::Vector {
            x: millimetres,
            y: millimetres,
            z: millimetres,
        };
        let mut header = builder.into_header().unwrap();
        // laspy and pdal end the record with a zero byte
        header
            .set_wkt_crs(format!("{text}\0").into_bytes())
            .unwrap();
        let mut writer = las::Writer::from_path(path, header).unwrap();
        let [x, y, z] = point;
        writer
            .write_point(las::Point {
                x,
                y,
                z,
                gps_time: Some(0.0),
                ..Default::default()
            })
            .unwrap();
        writer.close().unwrap();
    }

    #[test]
    fn a_las_file_with_compound_wkt_in_feet_reaches_ecef_as_cs2cs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        write_las_with_well_known_text(&path, OREGON_FEET_WKT, [640_000.0, 850_000.0, 1000.0]);

        let scan = crate::read_located_point_cloud(&path, Some(32632), u64::MAX).unwrap();

        // echo 640000 850000 1000 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:2992+6360 EPSG:4978
        assert_ecef_near(
            scan.earth_position(&scan.cloud.points()[0]).unwrap(),
            [
                -2_504_676.445_215_874,
                -3_848_284.612_854_59,
                4_412_550.903_115_74,
            ],
        );
    }

    #[test]
    fn heights_of_a_las_file_in_a_2d_crs_are_in_the_unit_of_its_coordinates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        let (_, projected) = OREGON_FEET_WKT.split_once(",PROJCS").unwrap();
        let (projected, _) = projected.split_once(",VERT_CS").unwrap();
        write_las_with_well_known_text(
            &path,
            &format!("PROJCS{projected}"),
            [640_000.0, 850_000.0, 1000.0],
        );

        let scan = crate::read_located_point_cloud(&path, None, u64::MAX).unwrap();
        // echo 640000 850000 304.8 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:2992 EPSG:4978
        assert_ecef_near(
            scan.earth_position(&scan.cloud.points()[0]).unwrap(),
            [
                -2_504_676.444_976_884,
                -3_848_284.612_487_396,
                4_412_550.902_691_868,
            ],
        );

        let exported = crate::read_point_cloud_wgs84(&path, &Default::default(), u64::MAX)
            .unwrap()
            .points;
        assert!((exported[0].z - 304.8).abs() < 1e-6, "{}", exported[0].z);
    }

    const GEOID_METRES: f64 = 47.0;

    fn register_flat_egm2008_over_the_alps() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            const NODES: i32 = 3;
            // gtx files start with the south west node, the steps in degrees, and the rows and columns
            let mut gtx: Vec<u8> = [44.0f64, 6.0, 1.0, 1.0].map(f64::to_be_bytes).concat();
            gtx.extend([NODES, NODES].map(i32::to_be_bytes).concat());
            gtx.extend((GEOID_METRES as f32).to_be_bytes().repeat(9));
            projicio_core::horizontal_shift_grid::register_bytes("egm08_25.gtx", &gtx).unwrap();
        });
    }

    fn write_las_with_geo_keys(path: &Path, keys: &[[u16; 4]], [x, y, z]: [f64; 3]) {
        let mut builder = las::Builder::from((1, 2));
        let scaled = |scale, offset| las::Transform { scale, offset };
        builder.transforms = las::Vector {
            x: scaled(1e-7, x),
            y: scaled(1e-7, y),
            z: scaled(0.001, 0.0),
        };
        let header = [[1, 1, 0, keys.len() as u16]];
        builder.vlrs.push(las::Vlr {
            user_id: "LASF_Projection".to_string(),
            record_id: 34735,
            description: String::new(),
            data: [&header, keys]
                .concat()
                .concat()
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        });
        let mut writer = las::Writer::from_path(path, builder.into_header().unwrap()).unwrap();
        let point = las::Point {
            x,
            y,
            z,
            ..Default::default()
        };
        writer.write_point(point).unwrap();
        writer.close().unwrap();
    }

    fn heights_on_tiles_and_in_exports(path: &Path, upload: &crate::UploadReference) -> [f64; 2] {
        let scan = crate::read_merged_point_cloud(
            &[path.to_path_buf()],
            upload,
            u64::MAX,
            &tiletopia_core::tiling_progress::TilingProgress::unreported(),
        )
        .unwrap();
        let [x, y, z] = scan.earth_position(&scan.cloud.points()[0]).unwrap();
        let on_tiles = Transformer::new(
            CrsDef::Epsg(EARTH_CENTERED_EARTH_FIXED_EPSG),
            CrsDef::Epsg(WGS84_GEOGRAPHIC_3D_EPSG),
        )
        .transform(Coord3D { x, y, z })
        .unwrap()
        .z;
        let exported = crate::read_point_cloud_wgs84(path, upload, u64::MAX).unwrap();
        [on_tiles, exported.points[0].z]
    }

    #[test]
    fn scan_heights_are_above_sea_level_unless_the_file_or_the_upload_says_otherwise() {
        use crate::HeightReference::{MeanSeaLevel, Wgs84};
        const FOOT: f64 = 0.3048;
        const US_SURVEY_FOOT: f64 = 0.304_800_609_601_219;
        const UTM_32: [u16; 4] = [3072, 0, 1, 32632];
        const LONGITUDE_AND_LATITUDE: [u16; 4] = [2048, 0, 1, 4326];
        // 5103 is NAVD88 in geotiff 1.0, 9003 the US survey foot and 9002 the foot
        const NAVD88_IN_US_FEET: [[u16; 4]; 2] = [[4096, 0, 1, 5103], [4099, 0, 1, 9003]];
        const ELLIPSOIDAL_FEET: [[u16; 4]; 2] = [[4096, 0, 1, 5030], [4099, 0, 1, 9002]];
        const ON_THE_MAP: [f64; 2] = [300_050.0, 5_000_050.0];
        const IN_DEGREES: [f64; 2] = [6.46, 45.1];

        register_flat_egm2008_over_the_alps();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        let without_grid = 100.0 * US_SURVEY_FOOT;
        for (horizontal, [x, y], vertical, heights, expected) in [
            (UTM_32, ON_THE_MAP, &[][..], None, 100.0 + GEOID_METRES),
            (UTM_32, ON_THE_MAP, &[], Some(Wgs84), 100.0),
            (UTM_32, ON_THE_MAP, &NAVD88_IN_US_FEET, None, without_grid),
            (
                UTM_32,
                ON_THE_MAP,
                &NAVD88_IN_US_FEET,
                Some(MeanSeaLevel),
                without_grid + GEOID_METRES,
            ),
            (
                UTM_32,
                ON_THE_MAP,
                &NAVD88_IN_US_FEET,
                Some(Wgs84),
                without_grid,
            ),
            (UTM_32, ON_THE_MAP, &ELLIPSOIDAL_FEET, None, 100.0 * FOOT),
            (LONGITUDE_AND_LATITUDE, IN_DEGREES, &[], None, 100.0),
            (
                LONGITUDE_AND_LATITUDE,
                IN_DEGREES,
                &[],
                Some(MeanSeaLevel),
                100.0 + GEOID_METRES,
            ),
        ] {
            let keys = [&[horizontal], vertical].concat();
            write_las_with_geo_keys(&path, &keys, [x, y, 100.0]);
            let upload = crate::UploadReference { crs: None, heights };
            for height in heights_on_tiles_and_in_exports(&path, &upload) {
                assert!(
                    (height - expected).abs() < 1e-3,
                    "{height} is not {expected} with {keys:?} and {heights:?}"
                );
            }
        }
    }

    #[test]
    fn heights_above_sea_level_of_a_scan_in_feet_are_in_feet() {
        const UTM_32_IN_FEET: &str = r#"PROJCS["UTM 32N (ft)",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",1640419.94750656],PARAMETER["false_northing",-16076115.4855643],UNIT["foot",0.3048]]"#;
        register_flat_egm2008_over_the_alps();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        let [x, y] = [300_050.0, 100_050.0].map(|metres: f64| metres / 0.3048);
        write_las_with_well_known_text(&path, UTM_32_IN_FEET, [x, y, 1000.0]);

        for height in heights_on_tiles_and_in_exports(&path, &Default::default()) {
            assert!((height - 304.8 - GEOID_METRES).abs() < 1e-3, "{height}");
        }
    }

    #[test]
    fn a_las_file_with_a_local_crs_is_refused_as_one_with_no_crs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        write_las_with_well_known_text(
            &path,
            r#"LOCAL_CS["scanner",UNIT["metre",1]]"#,
            [1.0, 2.0, 3.0],
        );

        let Err(error) = crate::read_located_point_cloud(&path, None, u64::MAX) else {
            panic!("a scan in its scanner's coordinates has no place on the earth");
        };
        let message = error.to_string();
        assert!(
            message.contains("scan.las") && message.contains("crs"),
            "{message}"
        );

        let geocentric = crate::read_located_point_cloud(&path, Some(4978), u64::MAX).unwrap();
        assert_eq!(
            geocentric
                .earth_position(&geocentric.cloud.points()[0])
                .unwrap(),
            [1.0, 2.0, 3.0]
        );
    }

    #[test]
    fn a_prj_file_in_an_older_datum_reaches_ecef_as_cs2cs() {
        const ED50_UTM_32N_PRJ: &str = r#"PROJCS["ED_1950_UTM_Zone_32N",GEOGCS["GCS_European_1950",DATUM["D_European_1950",SPHEROID["International_1924",6378388.0,297.0]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["False_Easting",500000.0],PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",9.0],PARAMETER["Scale_Factor",0.9996],PARAMETER["Latitude_Of_Origin",0.0],UNIT["Meter",1.0]]"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.ply");
        std::fs::write(
            &path,
            "ply\nformat ascii 1.0\nelement vertex 1\nproperty double x\nproperty double y\n\
             property double z\nend_header\n500000 5300000 100\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("scan.prj"), ED50_UTM_32N_PRJ).unwrap();

        let scan = crate::read_located_point_cloud(&path, None, u64::MAX).unwrap();

        // echo 500000 5300000 100 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:23032 EPSG:4978
        assert_ecef_near(
            scan.earth_position(&scan.cloud.points()[0]).unwrap(),
            [
                4_235_257.553_726_329,
                670_715.202_202_163,
                4_705_889.430_614_822,
            ],
        );
    }

    #[test]
    fn unreadable_wkt_fails_unless_the_upload_names_a_crs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        write_las_with_well_known_text(&path, r#"PROJCS["cut off"#, [155_000.0, 463_000.0, 10.0]);

        assert!(crate::read_located_point_cloud(&path, None, u64::MAX).is_err());

        let scan = crate::read_located_point_cloud(&path, Some(7415), u64::MAX).unwrap();
        assert_ecef_near(
            scan.earth_position(&scan.cloud.points()[0]).unwrap(),
            [
                3_904_025.804_142_007,
                368_159.390_888_434,
                5_013_422.717_840_361,
            ],
        );
    }

    #[test]
    fn dutch_compound_points_reach_ecef_with_their_heights_as_cs2cs_without_grids() {
        let mut points = [[155_000.0, 463_000.0, 10.0]];

        reproject_to_ecef(&mut points, CrsDef::Epsg(7415)).unwrap();

        // echo 155000 463000 10 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:7415 EPSG:4978
        assert_ecef_near(
            points[0],
            [
                3_904_025.804_142_007,
                368_159.390_888_434,
                5_013_422.717_840_361,
            ],
        );
    }

    #[test]
    fn detect_unknown_for_missing_file() {
        let crs = detect_crs(Path::new("/nonexistent/file.las"));
        assert!(matches!(crs, DetectedCrs::Unknown));
    }
}
