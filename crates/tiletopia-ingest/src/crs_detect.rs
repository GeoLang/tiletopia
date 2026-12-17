//! CRS detection and auto-reprojection for ingested geospatial data.
//!
//! Detects coordinate reference systems from LAS VLRs, GeoTIFF tags,
//! and .prj sidecar files, then reprojects to WGS84 when needed.

use std::path::Path;
use tiletopia_core::crs::{Coord3D, CrsDef, PointCloudRoute, ReprojError, Transformer};

pub(crate) const WGS84_GEODETIC_EPSG: u32 = 4326;
pub const WGS84_GEOGRAPHIC_3D_EPSG: u32 = 4979;
const EARTH_CENTERED_EARTH_FIXED_EPSG: u32 = 4978;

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
            Self::WellKnownText(_) | Self::Unknown => None,
        }
    }

    pub fn definition(&self) -> Option<CrsDef> {
        match self {
            Self::WellKnownText(text) => Some(CrsDef::Wkt(text.clone())),
            _ => self.to_epsg().map(CrsDef::Epsg),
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
    // TODO: orthometric heights are off by the geoid undulation, no geoid grid ships to correct them
    PointCloudRoute::new(source, CrsDef::Epsg(EARTH_CENTERED_EARTH_FIXED_EPSG))
}

const LOCAL_WKT_KEYWORDS: [&str; 3] = ["LOCAL_CS", "ENGCRS", "ENGINEERINGCRS"];

fn las_well_known_text(header: &las::Header) -> Option<DetectedCrs> {
    let text = String::from_utf8_lossy(header.get_wkt_crs_bytes()?);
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
    match las::Reader::from_path(path) {
        Ok(reader) => detect_crs_from_las_header(reader.header()),
        Err(_) => DetectedCrs::Unknown,
    }
}

pub fn detect_crs_from_las_header(header: &las::Header) -> DetectedCrs {
    if header.has_wkt_crs()
        && let Some(crs) = las_well_known_text(header)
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

fn parse_geo_key_directory(data: &[u8]) -> DetectedCrs {
    let (pairs, _) = data.as_chunks::<2>();
    let keys: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    geo_keys_epsg(&keys).map_or(DetectedCrs::Unknown, classify_epsg)
}

/// Detect CRS from a GeoTIFF's tags.
///
/// Reads tag 34735 (GeoKeyDirectoryTag) for EPSG codes, and
/// tag 34737 (GeoAsciiParamsTag) for WKT-based identification.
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

    // Try GeoKeyDirectoryTag (34735)
    if let Ok(keys) = decoder.get_tag_u16_vec(tiff::tags::Tag::GeoKeyDirectoryTag)
        && let Some(code) = geo_keys_epsg(&keys)
    {
        return classify_epsg(code);
    }

    // Try GeoAsciiParamsTag (34737) for WKT strings
    if let Ok(ascii) = decoder.get_tag_ascii_string(tiff::tags::Tag::GeoAsciiParamsTag) {
        return detect_crs_from_wkt(&ascii);
    }

    DetectedCrs::Unknown
}

/// Detect CRS from a .prj sidecar file (ESRI WKT format).
pub fn detect_crs_from_prj(path: &Path) -> DetectedCrs {
    let prj_path = path.with_extension("prj");
    let content = match std::fs::read_to_string(&prj_path) {
        Ok(s) => s,
        Err(_) => return DetectedCrs::Unknown,
    };
    detect_crs_from_wkt(&content)
}

/// Basic WKT CRS detection.
fn detect_crs_from_wkt(wkt: &str) -> DetectedCrs {
    let upper = wkt.to_uppercase();

    // Check for UTM zones (underscore format)
    if let Some(crs) = parse_utm_from_wkt(&upper, "UTM_ZONE_") {
        return crs;
    }

    // Check for UTM in "Zone XX" format
    if let Some(crs) = parse_utm_from_wkt(&upper, "UTM ZONE ") {
        return crs;
    }

    // WGS 84
    if (upper.contains("GCS_WGS_1984")
        || upper.contains("\"WGS 84\"")
        || upper.contains("\"WGS_1984\""))
        && !upper.starts_with("PROJCS")
    {
        return DetectedCrs::Wgs84;
    }

    // Try to find EPSG code in AUTHORITY tag
    if let Some(pos) = upper.find("AUTHORITY[\"EPSG\",\"") {
        let after = &upper[pos + 18..];
        if let Some(code) = after
            .find('"')
            .and_then(|end| after[..end].parse::<u32>().ok())
        {
            return classify_epsg(code);
        }
    }

    DetectedCrs::Unknown
}

fn parse_utm_from_wkt(upper: &str, pattern: &str) -> Option<DetectedCrs> {
    let pos = upper.find(pattern)?;
    let after = &upper[pos + pattern.len()..];
    let zone_str = after.split(|c: char| !c.is_ascii_digit()).next()?;
    let zone: u32 = zone_str.parse().ok()?;
    if !(1..=60).contains(&zone) {
        return None;
    }
    let north = !upper.contains("SOUTH") && !after.starts_with('S');
    Some(DetectedCrs::Utm { zone, north })
}

/// Attempt to detect CRS for any file (tries all methods).
pub fn detect_crs(path: &Path) -> DetectedCrs {
    match path.extension().and_then(|e| e.to_str()) {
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

/// Reproject the points of a point cloud from source CRS to WGS84 (lon, lat, height).
pub fn reproject_to_wgs84(points: &mut [[f64; 3]], from: &DetectedCrs) -> Result<(), ReprojError> {
    let Some(source) = from.definition() else {
        return Ok(());
    };

    let route = PointCloudRoute::new(source, CrsDef::Epsg(WGS84_GEODETIC_EPSG))?;
    for point in points {
        *point = route.apply(*point)?;
    }
    Ok(())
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

    #[test]
    fn wkt_utm_detection() {
        let wkt = r#"PROJCS["WGS 84 / UTM_Zone_32N",GEOGCS["GCS_WGS_1984"]]"#;
        match detect_crs_from_wkt(wkt) {
            DetectedCrs::Utm { zone, north } => {
                assert_eq!(zone, 32);
                assert!(north);
            }
            other => panic!("expected UTM zone 32N, got {other:?}"),
        }
    }

    #[test]
    fn wkt_wgs84_detection() {
        let wkt = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984"]]"#;
        assert!(matches!(detect_crs_from_wkt(wkt), DetectedCrs::Wgs84));
    }

    #[test]
    fn wkt_authority_detection() {
        let wkt = r#"GEOGCS["foo",AUTHORITY["EPSG","4978"]]"#;
        assert!(matches!(detect_crs_from_wkt(wkt), DetectedCrs::Ecef));
    }

    #[test]
    fn reproject_utm_to_wgs84() {
        // Zurich is roughly at UTM 32N: easting=465000, northing=5248000
        let mut points = [[465_000.0, 5_248_000.0, 400.0]];
        reproject_to_wgs84(
            &mut points,
            &DetectedCrs::Utm {
                zone: 32,
                north: true,
            },
        )
        .unwrap();

        // Should be roughly lon=8.5, lat=47.4
        assert!((points[0][0] - 8.5).abs() < 0.5, "lon={}", points[0][0]);
        assert!((points[0][1] - 47.4).abs() < 0.5, "lat={}", points[0][1]);
    }

    #[test]
    fn reproject_ecef_to_wgs84() {
        // ECEF for roughly (lat=0, lon=0, h=0) → (WGS84_A, 0, 0)
        let a = 6_378_137.0;
        let mut points = [[a, 0.0, 0.0]];
        reproject_to_wgs84(&mut points, &DetectedCrs::Ecef).unwrap();

        assert!((points[0][0]).abs() < 0.001, "lon={}", points[0][0]);
        assert!((points[0][1]).abs() < 0.001, "lat={}", points[0][1]);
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

        let scan = crate::read_located_point_cloud(&path, None).unwrap();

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

        let scan = crate::read_located_point_cloud(&path, Some(32632)).unwrap();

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

        let scan = crate::read_located_point_cloud(&path, None).unwrap();
        // echo 640000 850000 304.8 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:2992 EPSG:4978
        assert_ecef_near(
            scan.earth_position(&scan.cloud.points()[0]).unwrap(),
            [
                -2_504_676.444_976_884,
                -3_848_284.612_487_396,
                4_412_550.902_691_868,
            ],
        );

        let exported = crate::read_point_cloud_wgs84(&path).unwrap();
        assert!((exported[0].z - 304.8).abs() < 1e-6, "{}", exported[0].z);
    }

    #[test]
    fn a_las_file_with_a_local_crs_is_read_as_one_with_no_crs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        write_las_with_well_known_text(
            &path,
            r#"LOCAL_CS["scanner",UNIT["metre",1]]"#,
            [1.0, 2.0, 3.0],
        );

        let scan = crate::read_located_point_cloud(&path, None).unwrap();

        assert_eq!(
            scan.earth_position(&scan.cloud.points()[0]).unwrap(),
            [1.0, 2.0, 3.0]
        );
    }

    #[test]
    fn unreadable_wkt_fails_unless_the_upload_names_a_crs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        write_las_with_well_known_text(&path, r#"PROJCS["cut off"#, [155_000.0, 463_000.0, 10.0]);

        assert!(crate::read_located_point_cloud(&path, None).is_err());

        let scan = crate::read_located_point_cloud(&path, Some(7415)).unwrap();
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
