//! Custom CRS reprojection support.
//!
//! Transforms coordinates between arbitrary coordinate reference systems.
//! Supports EPSG codes, WKT, and PROJ strings.

use std::collections::BTreeMap;

pub use projicio_core::iso19111::CfAttributeValue;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::iso19111::{Crs, WktDialect, WktLayout};
use projicio_core::registry::{self, CrsKind};
use projicio_core::{Coord3d, Transform};

use crate::spatial::GeodeticPosition;

/// Supported CRS definitions.
#[derive(Debug, Clone, PartialEq)]
pub enum CrsDef {
    /// EPSG code (e.g., 4326 for WGS84, 32632 for UTM zone 32N)
    Epsg(u32),
    /// PROJ.4 string
    Proj(String),
    /// WKT definition
    Wkt(String),
}

fn metres_per_projected_axis_unit(crs: &Crs) -> Option<f64> {
    match crs {
        Crs::Projected(projected) => {
            Some(projected.coordinate_system.axes[0].unit.conversion_to_si)
        }
        Crs::Compound(compound) => metres_per_projected_axis_unit(compound.components.first()?),
        _ => None,
    }
}

pub(crate) fn height_axis_unit(crs: &Crs) -> Option<f64> {
    let height_axis = match (crs, crs.extract_vertical_crs()) {
        (_, Some(vertical)) => vertical.coordinate_system().axes.first(),
        (Crs::Geographic(geographic), None) => geographic.coordinate_system.axes.get(2),
        (Crs::Projected(projected), None) => projected.coordinate_system.axes.get(2),
        _ => None,
    };
    height_axis.map(|axis| axis.unit.conversion_to_si)
}

#[derive(Debug, Clone, Copy)]
pub struct AxisUnits {
    pub metres_per_projected_unit: Option<f64>,
    pub metres_per_height_unit: Option<f64>,
}

impl CrsDef {
    pub fn from_cf_grid_mapping(
        attributes: &BTreeMap<String, CfAttributeValue>,
    ) -> Result<Self, ReprojError> {
        Crs::from_cf_grid_mapping(attributes, Some("m"))
            .and_then(|crs| crs.to_wkt(WktDialect::Wkt2_2019, WktLayout::SingleLine))
            .map(Self::Wkt)
            .map_err(|error| ReprojError::Projicio(error.to_string()))
    }

    pub(crate) fn parsed(&self) -> Result<Crs, ReprojError> {
        match self {
            Self::Epsg(code) => create_coordinate_reference_system(*code),
            // Crs::from_proj_string does not read two joined codes such as EPSG:25832+7837
            Self::Proj(definition) if definition.starts_with("EPSG:") => {
                Crs::from_user_input(definition)
            }
            Self::Proj(definition) => Crs::from_proj_string(definition),
            Self::Wkt(definition) => Crs::from_wkt(definition),
        }
        .map_err(|error| ReprojError::Projicio(error.to_string()))
    }

    pub fn wgs84_above_sea_level() -> Self {
        // 3855 is EGM2008
        Self::Proj("EPSG:4326+3855".to_string())
    }

    pub fn horizontal(&self) -> Result<Self, ReprojError> {
        match self.parsed()? {
            Crs::Compound(compound) => compound.components[0]
                .to_wkt(WktDialect::Wkt2_2019, WktLayout::SingleLine)
                .map(Self::Wkt)
                .map_err(|error| ReprojError::Projicio(error.to_string())),
            _ => Ok(self.clone()),
        }
    }

    pub fn to_wkt1(&self) -> Result<String, ReprojError> {
        self.parsed()?
            .to_wkt(WktDialect::Wkt1Gdal, WktLayout::SingleLine)
            .map_err(|error| ReprojError::Projicio(error.to_string()))
    }

    pub fn name(&self) -> Result<String, ReprojError> {
        Ok(self.parsed()?.name().to_string())
    }

    pub fn axis_units(&self) -> Result<AxisUnits, ReprojError> {
        let crs = self.parsed()?;
        Ok(AxisUnits {
            metres_per_projected_unit: metres_per_projected_axis_unit(&crs),
            metres_per_height_unit: height_axis_unit(&crs),
        })
    }

    pub fn metres_per_height_unit(&self) -> Result<f64, ReprojError> {
        // proj passes the z of a 2D CRS through unchanged
        Ok(self.axis_units()?.metres_per_height_unit.unwrap_or(1.0))
    }

    pub fn is_geocentric(&self) -> Result<bool, ReprojError> {
        Ok(matches!(self.parsed()?, Crs::Geodetic(_)))
    }

    pub fn definition(&self) -> String {
        match self {
            Self::Epsg(code) => format!("EPSG:{code}"),
            Self::Proj(text) | Self::Wkt(text) => text.clone(),
        }
    }
}

/// A coordinate reprojection transformer.
#[derive(Debug, Clone)]
pub struct Transformer {
    pub source: CrsDef,
    pub target: CrsDef,
}

/// A 3D coordinate.
#[derive(Debug, Clone, Copy)]
pub struct Coord3D {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Debug, Clone)]
pub struct SourcePoint {
    pub crs: CrsDef,
    pub position: Coord3D,
}

/// How a source/target pair is transformed.
pub enum Route {
    Identity,
    Projicio(Box<Transform>),
}

impl Transformer {
    /// Create a new transformer from source to target CRS.
    pub fn new(source: CrsDef, target: CrsDef) -> Self {
        Self { source, target }
    }

    /// Transform a single coordinate from source to target CRS.
    pub fn transform(&self, coord: Coord3D) -> Result<Coord3D, ReprojError> {
        self.route()?.apply(coord)
    }

    /// Transform a batch of coordinates.
    pub fn transform_batch(&self, coords: &[Coord3D]) -> Result<Vec<Coord3D>, ReprojError> {
        let route = self.route()?;
        coords.iter().map(|c| route.apply(*c)).collect()
    }

    pub fn route(&self) -> Result<Route, ReprojError> {
        match (&self.source, &self.target) {
            (CrsDef::Epsg(source), CrsDef::Epsg(target)) if source == target => Ok(Route::Identity),
            (source, target) => Ok(Route::Projicio(Box::new(build_transform(source, target)?))),
        }
    }
}

impl Route {
    pub fn apply(&self, coord: Coord3D) -> Result<Coord3D, ReprojError> {
        match self {
            Self::Identity => Ok(coord),
            Self::Projicio(transform) => {
                let Coord3d { x, y, z } = transform
                    .convert(Coord3d::new(coord.x, coord.y, coord.z))
                    .map_err(|error| ReprojError::Projicio(error.to_string()))?;
                Ok(Coord3D { x, y, z })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HeightsAbove {
    Ellipsoid,
    SeaLevel,
}

pub struct PointCloudRoute(PointCloudFrame);

enum PointCloudFrame {
    ReferenceSystem {
        route: Route,
        route_heights_per_file_height: f64,
        from_sea_level: Option<Route>,
    },
    EastNorthUp {
        to_ecef: [f64; 16],
    },
}

impl PointCloudRoute {
    pub fn new(source: CrsDef, target: CrsDef) -> Result<Self, ReprojError> {
        let units = source.axis_units()?;
        Ok(Self(PointCloudFrame::ReferenceSystem {
            // projicio takes the z of a 2D CRS as metres, and a scan in feet has its heights in feet
            route_heights_per_file_height: match units.metres_per_height_unit {
                Some(_) => 1.0,
                None => units.metres_per_projected_unit.unwrap_or(1.0),
            },
            route: Transformer::new(source, target).route()?,
            from_sea_level: None,
        }))
    }

    pub fn with_heights_above(
        reference: HeightsAbove,
        metres_per_height_unit: f64,
        horizontal: CrsDef,
        target: CrsDef,
    ) -> Result<Self, ReprojError> {
        const WGS84_WITH_ELLIPSOIDAL_HEIGHTS: CrsDef = CrsDef::Epsg(4979);
        // projicio can choose another datum shift for a system that is joined with EGM2008, so the geoid is a step of its own
        let (route, from_sea_level) = match reference {
            HeightsAbove::Ellipsoid => (Transformer::new(horizontal, target), None),
            HeightsAbove::SeaLevel => (
                Transformer::new(horizontal, WGS84_WITH_ELLIPSOIDAL_HEIGHTS),
                Some(Transformer::new(CrsDef::wgs84_above_sea_level(), target).route()?),
            ),
        };
        Ok(Self(PointCloudFrame::ReferenceSystem {
            route: route.route()?,
            route_heights_per_file_height: metres_per_height_unit,
            from_sea_level,
        }))
    }

    pub fn from_east_north_up(origin: &GeodeticPosition) -> Self {
        Self(PointCloudFrame::EastNorthUp {
            to_ecef: origin.east_north_up_to_ecef(),
        })
    }

    pub fn apply(&self, [x, y, z]: [f64; 3]) -> Result<[f64; 3], ReprojError> {
        match &self.0 {
            PointCloudFrame::ReferenceSystem {
                route,
                route_heights_per_file_height,
                from_sea_level,
            } => {
                let z = z * route_heights_per_file_height;
                let mut point = route.apply(Coord3D { x, y, z })?;
                if let Some(from_sea_level) = from_sea_level {
                    point = from_sea_level.apply(point)?;
                }
                Ok([point.x, point.y, point.z])
            }
            PointCloudFrame::EastNorthUp { to_ecef } => Ok([0, 1, 2].map(|row| {
                to_ecef[row] * x + to_ecef[row + 4] * y + to_ecef[row + 8] * z + to_ecef[row + 12]
            })),
        }
    }
}

fn build_transform(source: &CrsDef, target: &CrsDef) -> Result<Transform, ReprojError> {
    Transform::new(&source.definition(), &target.definition())
        .map_err(|error| ReprojError::Projicio(error.to_string()))
}

#[derive(Debug, Clone)]
pub struct CrsAtPlace {
    pub code: u32,
    pub name: &'static str,
    pub longitude: f64,
    pub latitude: f64,
    pub kilometres_away: f64,
}

pub fn projected_systems_near(
    longitude: f64,
    latitude: f64,
    position: [f64; 2],
) -> Vec<CrsAtPlace> {
    const EPSG_CRS_CODES: std::ops::RangeInclusive<u32> = 1024..=32_767;
    const KILOMETRES_PER_DEGREE: f64 = 111.195;
    let [x, y] = position;
    let mut systems: Vec<CrsAtPlace> = EPSG_CRS_CODES
        .filter_map(registry::metadata)
        .filter(|crs| crs.kind == CrsKind::Projected && !crs.deprecated)
        .filter(|crs| {
            crs.extent
                .and_then(|extent| extent.bounds)
                .is_some_and(|bounds| bounds.contains(longitude, latitude))
        })
        .filter_map(|crs| {
            let route = Transformer::new(CrsDef::Epsg(crs.code), CrsDef::Epsg(4326)).route();
            let placed = route.ok()?.apply(Coord3D { x, y, z: 0.0 }).ok()?;
            let east = (placed.x - longitude) * latitude.to_radians().cos();
            let kilometres_away = east.hypot(placed.y - latitude) * KILOMETRES_PER_DEGREE;
            kilometres_away.is_finite().then_some(CrsAtPlace {
                code: crs.code,
                name: crs.name,
                longitude: placed.x,
                latitude: placed.y,
                kilometres_away,
            })
        })
        .collect();
    systems.sort_by(|a, b| a.kilometres_away.total_cmp(&b.kilometres_away));
    systems
}

/// Reprojection errors.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ReprojError {
    #[error("projicio error: {0}")]
    Projicio(String),
    #[error("{0}")]
    Heights(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use projicio_core::Ellipsoid;

    #[test]
    fn a_click_kilometres_from_an_oregon_scan_finds_its_system_in_feet_first() {
        let systems = projected_systems_near(-123.3, 44.4, [637_290.76, 851_209.905]);

        let same_place: Vec<u32> = systems
            .iter()
            .take_while(|crs| crs.kilometres_away < 100.0)
            .map(|crs| crs.code)
            .collect();
        assert!(same_place.contains(&2992), "{systems:?}");
        assert_eq!(same_place.len(), 5, "{systems:?}");
    }

    // the content of a typical ESRI .prj: NAD83 UTM zone 18N
    const UTM_18N_WKT: &str = r#"PROJCS["NAD_1983_UTM_Zone_18N",GEOGCS["GCS_North_American_1983",DATUM["D_North_American_1983",SPHEROID["GRS_1980",6378137.0,298.257222101]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["False_Easting",500000.0],PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",-75.0],PARAMETER["Scale_Factor",0.9996],PARAMETER["Latitude_Of_Origin",0.0],UNIT["Meter",1.0]]"#;

    // sqlite3 /usr/share/proj/proj.db "select conv_factor from unit_of_measure where code='9003'"
    const PROJ_DB_US_SURVEY_FOOT_METRES: f64 = 0.304_800_609_601_219_24;

    #[test]
    fn axis_units_come_from_the_crs_definition() {
        let metres = |crs: CrsDef| crs.axis_units().unwrap().metres_per_projected_unit;
        assert_eq!(metres(CrsDef::Epsg(32632)), Some(1.0));
        assert_eq!(
            metres(CrsDef::Epsg(2248)),
            Some(PROJ_DB_US_SURVEY_FOOT_METRES)
        );
        assert_eq!(metres(CrsDef::Epsg(4326)), None);
        assert!(CrsDef::Epsg(99999).axis_units().is_err());
        assert_eq!(metres(CrsDef::Epsg(7415)), Some(1.0));
        assert_eq!(
            metres(CrsDef::Epsg(8747)),
            Some(PROJ_DB_US_SURVEY_FOOT_METRES)
        );
        assert_eq!(
            metres(CrsDef::Proj("+proj=tmerc +to_meter=0.5".to_string())),
            Some(0.5)
        );
        assert_eq!(
            metres(CrsDef::Proj("+proj=tmerc +units=ft".to_string())),
            Some(0.3048)
        );
        assert_eq!(
            metres(CrsDef::Proj("+proj=tmerc +units=link".to_string())),
            Some(0.201168)
        );
        assert_eq!(metres(CrsDef::Wkt(UTM_18N_WKT.to_string())), Some(1.0));
        let utm_18n_in_feet = UTM_18N_WKT.replace(r#"UNIT["Meter",1.0]"#, r#"UNIT["Foot",0.3048]"#);
        assert_eq!(metres(CrsDef::Wkt(utm_18n_in_feet)), Some(0.3048));
    }

    #[test]
    fn test_identity_transform() {
        let t = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(4326));
        let c = Coord3D {
            x: 10.0,
            y: 48.0,
            z: 100.0,
        };
        let r = t.transform(c).unwrap();
        assert!((r.x - c.x).abs() < 1e-10);
    }

    #[test]
    fn test_wgs84_to_utm() {
        let t = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(32632));
        let c = Coord3D {
            x: 9.0,
            y: 48.0,
            z: 0.0,
        }; // lon=9, lat=48
        let r = t.transform(c).unwrap();
        assert!((r.x - 500_000.0).abs() < 1.0); // central meridian → 500km easting
    }

    #[test]
    fn test_roundtrip_utm() {
        let t_fwd = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(32632));
        let t_inv = Transformer::new(CrsDef::Epsg(32632), CrsDef::Epsg(4326));
        let c = Coord3D {
            x: 11.5,
            y: 47.3,
            z: 500.0,
        };
        let utm = t_fwd.transform(c).unwrap();
        let back = t_inv.transform(utm).unwrap();
        assert!((back.x - c.x).abs() < 1e-6);
        assert!((back.y - c.y).abs() < 1e-6);
    }

    #[test]
    fn test_wgs84_to_ecef() {
        let t = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(4978));
        let c = Coord3D {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        }; // null island
        let r = t.transform(c).unwrap();
        assert!((r.x - Ellipsoid::WGS84.a).abs() < 1.0);
        assert!(r.y.abs() < 1.0);
        assert!(r.z.abs() < 1.0);
    }

    #[test]
    fn test_transform_batch_projects_to_utm_and_keeps_z() {
        let coords = vec![Coord3D {
            x: 9.0,
            y: 48.0,
            z: 250.0,
        }];
        let result = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(32632))
            .transform_batch(&coords)
            .unwrap();
        assert_eq!(result.len(), 1);
        assert!((result[0].x - 500_000.0).abs() < 1.0, "{}", result[0].x);
        assert!((result[0].z - 250.0).abs() < 1e-9);
    }

    #[test]
    fn test_transform_from_wkt_definition() {
        let t = Transformer::new(CrsDef::Wkt(UTM_18N_WKT.to_string()), CrsDef::Epsg(4326));
        let c = Coord3D {
            x: 500_000.0,
            y: 4_510_000.0,
            z: 12.0,
        };
        let r = t.transform(c).unwrap();
        // false easting on a central meridian of -75 degrees
        assert!((r.x - (-75.0)).abs() < 1e-6, "lon={}", r.x);
        assert!((r.y - 40.74).abs() < 0.05, "lat={}", r.y);
        assert!((r.z - 12.0).abs() < 1e-9);
    }

    #[test]
    fn deeply_nested_wkt_raises_instead_of_overflowing_the_stack() {
        let origin = Coord3D {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        };
        let error = Transformer::new(CrsDef::Wkt("GEOGCRS[".repeat(100_000)), CrsDef::Epsg(4326))
            .transform(origin)
            .unwrap_err()
            .to_string();
        assert!(error.contains("nesting"), "{error}");
    }

    const TOLERANCE_METRES: f64 = 1e-6;
    const GEOGRAPHIC_TOLERANCE_DEGREES: f64 = 1e-10;

    fn assert_converts_to(
        crs_pair: (CrsDef, CrsDef),
        point: [f64; 3],
        expected: [f64; 3],
        horizontal_tolerance: f64,
    ) {
        let (from, to) = crs_pair;
        let [x, y, z] = point;
        let converted = Transformer::new(from, to)
            .transform(Coord3D { x, y, z })
            .unwrap();
        assert!(
            (converted.x - expected[0]).abs() < horizontal_tolerance
                && (converted.y - expected[1]).abs() < horizontal_tolerance
                && (converted.z - expected[2]).abs() < TOLERANCE_METRES,
            "{converted:?} is not {expected:?}"
        );
    }

    #[test]
    fn a_geocentric_point_reaches_a_utm_zone_with_its_height_as_cs2cs() {
        // echo 4223142.711736059 668880.094808960 4716950.644597953 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:4978 EPSG:32632
        assert_converts_to(
            (CrsDef::Epsg(4978), CrsDef::Epsg(32632)),
            [
                4_223_142.711_736_059,
                668_880.094_808_96,
                4_716_950.644_597_953,
            ],
            [500_000.0, 5_316_300.224_451_495, 99.999_999_999],
            TOLERANCE_METRES,
        );
    }

    #[test]
    fn wgs84_3d_heights_reach_a_utm_zone_as_cs2cs() {
        // echo 51.05 3.72 45.5 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 9 EPSG:4979 EPSG:32631
        assert_converts_to(
            (CrsDef::Epsg(4979), CrsDef::Epsg(32631)),
            [3.72, 51.05, 45.5],
            [550_467.514_243_125, 5_655_631.711_398_396, 45.5],
            TOLERANCE_METRES,
        );
    }

    #[test]
    fn a_dutch_compound_height_reaches_wgs84_3d_as_cs2cs_without_grids() {
        // echo 155000 463000 10 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 12 EPSG:7415 EPSG:4979
        assert_converts_to(
            (CrsDef::Epsg(7415), CrsDef::Epsg(4979)),
            [155_000.0, 463_000.0, 10.0],
            [5.387_203_508_483, 52.155_172_302_577, 10.0],
            GEOGRAPHIC_TOLERANCE_DEGREES,
        );
    }

    #[test]
    fn a_us_survey_foot_compound_height_reaches_wgs84_3d_in_metres_as_cs2cs() {
        // echo 1268515.15 489532.10 99.9998 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 12 EPSG:8747 EPSG:4979
        assert_converts_to(
            (CrsDef::Epsg(8747), CrsDef::Epsg(4979)),
            [1_268_515.15, 489_532.10, 99.9998],
            [-77.154_207_807_441, 39.010_739_489_249, 30.48],
            GEOGRAPHIC_TOLERANCE_DEGREES,
        );
    }

    #[test]
    fn height_units_come_from_the_vertical_part_of_the_crs() {
        let metres = |crs: CrsDef| crs.metres_per_height_unit().unwrap();
        assert_eq!(metres(CrsDef::Epsg(8747)), PROJ_DB_US_SURVEY_FOOT_METRES);
        assert_eq!(metres(CrsDef::Epsg(7415)), 1.0);
        assert_eq!(metres(CrsDef::Epsg(4979)), 1.0);
        assert_eq!(metres(CrsDef::Epsg(2248)), 1.0);
        assert!(CrsDef::Epsg(99999).metres_per_height_unit().is_err());
    }

    #[test]
    fn joined_horizontal_and_vertical_codes_have_the_units_of_both() {
        let joined = CrsDef::Proj("EPSG:25832+6360".to_string());
        let units = joined.axis_units().unwrap();
        assert_eq!(units.metres_per_projected_unit, Some(1.0));
        assert_eq!(
            units.metres_per_height_unit,
            Some(PROJ_DB_US_SURVEY_FOOT_METRES)
        );
        assert!(PointCloudRoute::new(joined, CrsDef::Epsg(4978)).is_ok());
    }

    #[test]
    fn test_transformer_utm_roundtrip() {
        let fwd = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(32632));
        let inv = Transformer::new(CrsDef::Epsg(32632), CrsDef::Epsg(4326));
        let c = Coord3D {
            x: 9.0,
            y: 48.0,
            z: 100.0,
        };
        let utm = fwd.transform(c).unwrap();
        assert!((utm.x - 500_000.0).abs() < 1.0);
        let back = inv.transform(utm).unwrap();
        assert!((back.x - 9.0).abs() < 1e-6);
        assert!((back.y - 48.0).abs() < 1e-6);
        assert!((back.z - 100.0).abs() < 1e-6);
    }
}
