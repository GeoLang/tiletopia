use tiletopia_core::crs::CrsDef;
use tiletopia_core::height_axis::HeightAxis;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::crs_detect::parse_crs_definition;
use tiletopia_ingest::ifc_elements::{ModelOrigin, ecef_to_geodetic};
use tiletopia_ingest::landxml_reader::LandXml;

use crate::db::ModelPlacement;
use crate::photogrammetry::placement::{Georeference, place_in_east_north_up};

pub(crate) const LANDXML_EXTENSIONS: [&str; 2] = ["xml", "landxml"];

pub(crate) fn is_landxml(extension: &str) -> bool {
    LANDXML_EXTENSIONS.contains(&extension)
}

fn convert_metres_to_units_of(land_xml: &mut LandXml, crs: &CrsDef) -> Result<(), IngestError> {
    let metres_per_unit = crs.axis_units()?.metres_per_projected_unit.ok_or_else(|| {
        IngestError::ParseError(
            "the crs is not projected, and LandXML points are northing, easting and elevation"
                .to_string(),
        )
    })?;
    let metres_per_height_unit = crs.metres_per_height_unit()?;
    for surface in &mut land_xml.surfaces {
        for [x, y, z] in &mut surface.positions {
            *x /= metres_per_unit;
            *y /= metres_per_unit;
            *z /= metres_per_height_unit;
        }
        // place_in_east_north_up turns a normal's x and y by one unit of the crs, and its z by one metre
        for [x, y, _] in &mut surface.normals {
            *x /= metres_per_unit as f32;
            *y /= metres_per_unit as f32;
        }
    }
    Ok(())
}

pub(crate) struct LandXmlPlacement {
    pub(crate) origin: ModelOrigin,
    pub(crate) unused_datum_note: Option<String>,
}

pub(crate) fn place(
    land_xml: &mut LandXml,
    placement: &ModelPlacement,
) -> Result<LandXmlPlacement, IngestError> {
    let crs = match (&placement.crs, placement.position(), &land_xml.crs) {
        (Some(crs), _, _) | (None, None, Some(crs)) => crs,
        (None, Some(position), _) => {
            return Ok(LandXmlPlacement {
                origin: ModelOrigin {
                    longitude: position.longitude_degrees,
                    latitude: position.latitude_degrees,
                    height: position.ellipsoid_height,
                    x_axis_from_east_radians: 0.0,
                    model_point: [0.0; 3],
                },
                unused_datum_note: None,
            });
        }
        (None, None, None) => {
            return Err(IngestError::ParseError(
                "nothing places this LandXML: its CoordinateSystem has no epsgCode and no \
                 ogcWktCode, so upload it with crs, or with longitude and latitude"
                    .to_string(),
            ));
        }
    };
    let crs = parse_crs_definition(crs)
        .map_err(|reason| IngestError::ParseError(format!("crs {reason}")))?;
    let unused_datum_note = match &land_xml.vertical_datum {
        Some(datum) if HeightAxis::of(&crs)?.is_none() => Some(format!(
            "the file names the vertical datum {datum} and the crs has none, so its heights are \
             taken as heights above the ellipsoid. A compound crs such as EPSG:25832+7837 in the \
             upload converts them if this server has the geoid grid of that crs"
        )),
        _ => None,
    };
    convert_metres_to_units_of(land_xml, &crs)?;
    let east_north_up_to_ecef = place_in_east_north_up(
        &mut land_xml.surfaces,
        &Georeference {
            crs,
            east_offset: 0.0,
            north_offset: 0.0,
        },
    )
    .map_err(IngestError::ParseError)?;
    let origin = [12, 13, 14].map(|index| east_north_up_to_ecef[index]);
    let (latitude, longitude, height) = ecef_to_geodetic(origin);
    Ok(LandXmlPlacement {
        origin: ModelOrigin {
            longitude: longitude.to_degrees(),
            latitude: latitude.to_degrees(),
            height,
            x_axis_from_east_radians: 0.0,
            model_point: [0.0; 3],
        },
        unused_datum_note,
    })
}
