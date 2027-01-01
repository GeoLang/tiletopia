use projicio_core::iso19111::authority_factory::{
    create_coordinate_reference_system, create_unit_of_measure,
};
use projicio_core::iso19111::{
    CompoundCrs, Crs, ExtractedVerticalCrs, GeoKey, GeoKeyDirectory, GeoKeyValue, WktDialect,
    WktLayout,
};
use projicio_core::{Coord3d, Transform};

use crate::crs::{Coord3D, CrsDef, ReprojError, SourcePoint, height_axis_unit};

#[derive(Debug, Clone)]
pub struct HeightAxis {
    pub metres_per_unit: f64,
    pub names_a_datum: bool,
    vertical_crs: Option<Crs>,
}

fn projicio_error(error: projicio_core::Error) -> ReprojError {
    ReprojError::Projicio(error.to_string())
}

impl HeightAxis {
    pub fn of(definition: &CrsDef) -> Result<Option<Self>, ReprojError> {
        Ok(Self::of_crs(&definition.parsed()?))
    }

    fn of_crs(crs: &Crs) -> Option<Self> {
        let vertical_crs = crs.extract_vertical_crs().map(|vertical| match vertical {
            ExtractedVerticalCrs::Vertical(vertical) => Crs::Vertical(vertical.clone()),
            ExtractedVerticalCrs::DerivedVertical(derived) => Crs::DerivedVertical(derived.clone()),
        });
        height_axis_unit(crs).map(|metres_per_unit| Self {
            metres_per_unit,
            names_a_datum: true,
            vertical_crs,
        })
    }

    pub fn from_geo_keys(
        directory: &[u16],
        ascii_parameters: &str,
    ) -> Result<Option<Self>, ReprojError> {
        const WGS84: u16 = 4326;
        const VERTICAL_CRS: u16 = 4096;
        const VERTICAL_CITATION: u16 = 4097;
        const VERTICAL_DATUM: u16 = 4098;
        const VERTICAL_UNITS: u16 = 4099;
        const USER_DEFINED: u16 = 32767;
        const ASCII_PARAMETERS_TAG: u16 = 34737;

        let (entries, _) = directory.as_chunks::<4>();
        let mut keys = GeoKeyDirectory::geographic(WGS84);
        // the directory starts with a header the size of one key
        for &[id, tag, count, value] in entries.iter().skip(1) {
            // geotiff 1.0 numbers vertical systems 5101 to 5106 as EPSG numbers their datums
            let id = match (id, value) {
                (VERTICAL_CRS, 5101..=5106) => VERTICAL_DATUM,
                _ => id,
            };
            let value = match (id, tag) {
                (VERTICAL_CRS | VERTICAL_DATUM | VERTICAL_UNITS, 0) => GeoKeyValue::Short(value),
                (VERTICAL_CITATION, ASCII_PARAMETERS_TAG) => {
                    let start = usize::from(value);
                    let citation = ascii_parameters
                        .get(start..start + usize::from(count))
                        .unwrap_or_default();
                    GeoKeyValue::Ascii(citation.trim_end_matches('|').to_string())
                }
                _ => continue,
            };
            keys.keys.push(GeoKey { id, value });
        }
        let code = |id| keys.short(id).unwrap_or(0);
        let (crs, datum, units) = (
            code(VERTICAL_CRS),
            code(VERTICAL_DATUM),
            code(VERTICAL_UNITS),
        );
        if crs == 0 && datum == 0 && units == 0 {
            return Ok(None);
        }
        // geotiff 1.0 numbers ellipsoidal heights 5001 to 5033, and their datums 1000 higher
        let is_ellipsoidal = matches!(crs, 0 | 5001..=5033) && matches!(datum, 0 | 6001..=6033);
        if is_ellipsoidal {
            let metres_per_unit = match units {
                0 => 1.0,
                units => {
                    create_unit_of_measure(u32::from(units))
                        .map_err(projicio_error)?
                        .conversion_to_si
                }
            };
            return Ok(Some(Self {
                metres_per_unit,
                names_a_datum: crs != 0 || datum != 0,
                vertical_crs: None,
            }));
        }
        let named = match crs {
            0 | USER_DEFINED => Crs::from_geokeys(&keys),
            code => create_coordinate_reference_system(u32::from(code)),
        }
        .map_err(projicio_error)?;
        match Self::of_crs(&named) {
            Some(axis) => Ok(Some(axis)),
            None => Err(ReprojError::Heights(format!(
                "the vertical geokeys name {}, which has no height axis",
                named.name()
            ))),
        }
    }

    pub fn vertical_crs_name(&self) -> Option<&str> {
        self.vertical_crs.as_ref().map(Crs::name)
    }

    pub fn crs_with(&self, horizontal: &CrsDef) -> Result<String, ReprojError> {
        let vertical = self.vertical_crs.clone().ok_or_else(|| {
            ReprojError::Heights("the heights are above the ellipsoid already".to_string())
        })?;
        let horizontal = match horizontal.parsed()? {
            Crs::Compound(compound) => compound.components[0].clone(),
            horizontal => horizontal,
        };
        Crs::Compound(CompoundCrs {
            name: format!("{} + {}", horizontal.name(), vertical.name()),
            identifiers: Vec::new(),
            remarks: String::new(),
            domains: Vec::new(),
            components: vec![horizontal, vertical],
        })
        .to_wkt(WktDialect::Wkt2_2019, WktLayout::SingleLine)
        .map_err(projicio_error)
    }

    pub fn is_above_ellipsoid(&self) -> bool {
        self.vertical_crs.is_none()
    }

    pub fn is_above_egm96(&self) -> bool {
        self.vertical_crs
            .as_ref()
            .and_then(Crs::extract_vertical_crs)
            .is_some_and(|vertical| {
                let datum = vertical.datum().as_reference_frame().name;
                datum.replace('_', " ").eq_ignore_ascii_case("EGM96 geoid")
            })
    }
}

impl SourcePoint {
    pub fn missing_geoid(&self) -> Result<Option<String>, ReprojError> {
        let Some(axis) = HeightAxis::of(&self.crs)? else {
            return Ok(None);
        };
        if axis.is_above_ellipsoid() {
            return Ok(None);
        }
        let Coord3D { x, y, z } = self.position;
        EllipsoidHeights::new(&self.crs, &axis)?.missing_geoid(Coord3d::new(x, y, z))
    }
}

pub struct EllipsoidHeights {
    transform: Transform,
    metres_per_unit: f64,
    vertical_name: String,
}

impl EllipsoidHeights {
    pub fn new(horizontal: &CrsDef, axis: &HeightAxis) -> Result<Self, ReprojError> {
        const WGS84_GEOGRAPHIC_3D: &str = "EPSG:4979";
        let vertical_name = axis.vertical_crs_name().unwrap_or_default().to_string();
        let compound = axis.crs_with(horizontal)?;
        Ok(Self {
            transform: Transform::new(&compound, WGS84_GEOGRAPHIC_3D).map_err(projicio_error)?,
            metres_per_unit: axis.metres_per_unit,
            vertical_name,
        })
    }

    pub fn of(&self, metres_above_datum: Coord3D) -> Result<f64, ReprojError> {
        const UNCHANGED_METRES: f64 = 1e-6;
        let Coord3D { x, y, z } = metres_above_datum;
        let point = Coord3d::new(x, y, z / self.metres_per_unit);
        let height = self.transform.convert(point).map_err(projicio_error)?.z;
        // proj passes heights through unchanged where it has no geoid grid
        if (height.abs() - z.abs()).abs() < UNCHANGED_METRES
            && let Some(reason) = self.missing_geoid(point)?
        {
            return Err(ReprojError::Heights(reason));
        }
        Ok(height)
    }

    fn missing_geoid(&self, point: Coord3d) -> Result<Option<String>, ReprojError> {
        let choice = self.transform.explain(point).map_err(projicio_error)?;
        if !choice
            .chosen
            .name
            .contains("ballpark vertical transformation")
        {
            return Ok(None);
        }
        let place = format!("{} at {}, {}", self.vertical_name, point.x, point.y);
        // projicio has a url for the grids of proj-data, and the others are EPSG's file names
        let easiest_to_supply = choice.skipped.iter().min_by_key(|operation| {
            let grids = &operation.missing_grids;
            let without_url = grids.iter().filter(|grid| grid.url.is_none()).count();
            (without_url, grids.len())
        });
        Ok(Some(match easiest_to_supply {
            Some(operation) => {
                let grids: Vec<&str> = operation
                    .missing_grids
                    .iter()
                    .map(|grid| grid.name.as_str())
                    .collect();
                format!(
                    "{place} needs the grid {}, which this server does not have",
                    grids.join(" and ")
                )
            }
            None => format!("{place} has no known conversion to heights above the ellipsoid"),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US_SURVEY_FOOT_METRES: f64 = 0.304_800_609_601_219_24;
    const HEADER: [u16; 4] = [1, 1, 0, 1];

    fn axis_of_keys(keys: &[[u16; 4]], ascii: &str) -> HeightAxis {
        let directory = [&[HEADER], keys].concat().concat();
        HeightAxis::from_geo_keys(&directory, ascii)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn vertical_geo_keys_give_the_datum_and_the_unit() {
        let egm96 = axis_of_keys(&[[4096, 0, 1, 5773]], "");
        assert!(egm96.is_above_egm96());
        assert_eq!(egm96.metres_per_unit, 1.0);

        let navd88_in_feet = axis_of_keys(&[[4096, 0, 1, 6360]], "");
        assert!(!navd88_in_feet.is_above_egm96() && !navd88_in_feet.is_above_ellipsoid());
        assert!((navd88_in_feet.metres_per_unit - US_SURVEY_FOOT_METRES).abs() < 1e-15);

        let ellipsoidal_feet = axis_of_keys(&[[4096, 0, 1, 5030], [4099, 0, 1, 9002]], "");
        assert!(ellipsoidal_feet.is_above_ellipsoid());
        assert_eq!(ellipsoidal_feet.metres_per_unit, 0.3048);

        let wgs84_3d = axis_of_keys(&[[4096, 0, 1, 4979]], "");
        assert!(wgs84_3d.is_above_ellipsoid());

        let without_vertical_keys = [1, 1, 0, 1, 2048, 0, 1, 4326];
        let axis = HeightAxis::from_geo_keys(&without_vertical_keys, "").unwrap();
        assert!(axis.is_none());
    }

    #[test]
    fn a_vertical_system_numbered_by_geotiff_1_0_has_its_datum_and_unit() {
        let axis = axis_of_keys(&[[4096, 0, 1, 5103], [4099, 0, 1, 9003]], "");
        let datum = match axis.vertical_crs.unwrap() {
            Crs::Vertical(vertical) => vertical.datum.as_reference_frame().name.clone(),
            other => panic!("{} is no vertical system", other.name()),
        };
        assert_eq!(datum, "North American Vertical Datum 1988");
        assert!((axis.metres_per_unit - US_SURVEY_FOOT_METRES).abs() < 1e-15);
    }

    #[test]
    fn a_user_defined_vertical_key_with_a_datum_code_has_that_datum() {
        let keys = [
            [4096, 0, 1, 32767],
            [4097, 34737, 9, 4],
            [4098, 0, 1, 5171],
            [4099, 0, 1, 9002],
        ];
        let axis = axis_of_keys(&keys, "abc|heights|");
        assert!(axis.is_above_egm96());
        assert_eq!(axis.metres_per_unit, 0.3048);
    }

    fn register_egm2008_over_the_alps() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            const NODES: i32 = 5;
            const STEP_DEGREES: f64 = 0.25;
            // gtx files start with the south west node, the steps in degrees, and the rows and columns
            let mut gtx: Vec<u8> = [46.0, 7.0, STEP_DEGREES, STEP_DEGREES]
                .map(f64::to_be_bytes)
                .concat();
            gtx.extend([NODES, NODES].map(i32::to_be_bytes).concat());
            for row in 0..NODES {
                for column in 0..NODES {
                    let undulation = 40.0 + f64::from(column) + 2.0 * f64::from(row);
                    gtx.extend((undulation as f32).to_be_bytes());
                }
            }
            projicio_core::horizontal_shift_grid::register_bytes("egm08_25.gtx", &gtx).unwrap();
        });
    }

    #[test]
    fn egm2008_heights_in_metres_and_feet_reach_the_ellipsoid_as_cs2cs() {
        register_egm2008_over_the_alps();
        let above_ellipsoid = |axis: &HeightAxis, metres: f64| {
            EllipsoidHeights::new(&CrsDef::Epsg(4326), axis)
                .unwrap()
                .of(Coord3D {
                    x: 7.6,
                    y: 46.4,
                    z: metres,
                })
                .unwrap()
        };
        // echo 46.4 7.6 1000 | PROJ_DATA=<proj.db, proj.ini and the grid above> cs2cs -d 6 EPSG:4326+3855 EPSG:4979
        let in_metres = axis_of_keys(&[[4096, 0, 1, 3855]], "");
        assert!((above_ellipsoid(&in_metres, 1000.0) - 1045.6).abs() < 1e-5);

        // echo 7.6 46.4 1000 | PROJ_DATA=<as above> cs2cs -d 6 "$IN_FEET" EPSG:4979
        const IN_FEET: &str = r#"COMPD_CS["a",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],VERT_CS["EGM2008 height (ftUS)",VERT_DATUM["EGM2008 geoid",2005,AUTHORITY["EPSG","1027"]],UNIT["US survey foot",0.304800609601219],AXIS["Up",UP]]]"#;
        let in_feet = HeightAxis::of(&CrsDef::Wkt(IN_FEET.to_string()))
            .unwrap()
            .unwrap();
        let metres = 1000.0 * in_feet.metres_per_unit;
        assert!((above_ellipsoid(&in_feet, metres) - 350.400_61).abs() < 1e-5);
    }

    #[test]
    fn a_compound_crs_lacks_its_geoid_only_where_no_grid_covers_the_point() {
        register_egm2008_over_the_alps();
        let missing = |crs: &str, [x, y]: [f64; 2]| {
            let point = SourcePoint {
                crs: CrsDef::Proj(crs.to_string()),
                position: Coord3D { x, y, z: 0.0 },
            };
            point.missing_geoid().unwrap()
        };
        assert_eq!(missing("EPSG:4326+3855", [7.6, 46.4]), None);
        assert_eq!(missing("EPSG:4326", [7.6, 46.4]), None);
        assert_eq!(missing("EPSG:4979", [7.6, 46.4]), None);
        assert!(missing("EPSG:4326+3855", [9.6, 46.4]).is_some());
        // easting 390000 and northing 5700000 of zone 32 are in Germany
        let german = missing("EPSG:25832+7837", [390_000.0, 5_700_000.0]).unwrap();
        assert!(german.contains("de_bkg_gcg2016.tif"), "{german}");
    }

    #[test]
    fn a_place_past_the_edge_of_a_grid_is_refused() {
        register_egm2008_over_the_alps();
        let axis = axis_of_keys(&[[4096, 0, 1, 3855]], "");
        let past_the_edge = Coord3D {
            x: 9.6,
            y: 46.4,
            z: 1000.0,
        };
        let error = EllipsoidHeights::new(&CrsDef::Epsg(4326), &axis)
            .unwrap()
            .of(past_the_edge)
            .unwrap_err()
            .to_string();
        assert!(error.contains("EGM2008 height"), "{error}");
    }

    #[test]
    fn heights_with_no_grid_are_refused_with_its_name() {
        let refusal = |horizontal: u32, axis: &HeightAxis| {
            EllipsoidHeights::new(&CrsDef::Epsg(horizontal), axis)
                .unwrap()
                .of(Coord3D {
                    x: -100.0,
                    y: 40.0,
                    z: 100.0,
                })
                .unwrap_err()
                .to_string()
        };
        let navd88 = refusal(6318, &axis_of_keys(&[[4096, 0, 1, 5703]], ""));
        assert!(navd88.contains("NAVD88 height"), "{navd88}");
        assert!(
            navd88.contains("the grid us_noaa_g2018u0.tif, which"),
            "{navd88}"
        );

        let site_keys = [[4096, 0, 1, 32767], [4097, 34737, 13, 0]];
        let site = refusal(4326, &axis_of_keys(&site_keys, "site heights|"));
        assert!(site.contains("site heights"), "{site}");
        assert!(site.contains("no known conversion"), "{site}");
    }
}
