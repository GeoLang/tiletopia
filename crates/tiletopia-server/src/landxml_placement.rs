use tiletopia_core::crs::SourcePoint;
use tiletopia_core::height_axis::HeightAxis;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::crs_detect::parse_crs_definition;
use tiletopia_ingest::ifc_elements::{ModelOrigin, ecef_to_geodetic};
use tiletopia_ingest::landxml_reader::LandXml;

use crate::db::ModelPlacement;
use crate::photogrammetry::placement::{
    Georeference, convert_metres_to_units_of, place_in_east_north_up,
};

pub(crate) const LANDXML_EXTENSIONS: [&str; 2] = ["xml", "landxml"];

pub(crate) fn is_landxml(extension: &str) -> bool {
    LANDXML_EXTENSIONS.contains(&extension)
}

pub(crate) struct LandXmlPlacement {
    pub(crate) origin: ModelOrigin,
    pub(crate) unused_datum_note: Option<String>,
    pub(crate) source_point: Option<SourcePoint>,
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
                source_point: None,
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
             upload converts them"
        )),
        _ => None,
    };
    convert_metres_to_units_of(&mut land_xml.surfaces, &crs)?;
    let frame = place_in_east_north_up(
        &mut land_xml.surfaces,
        &Georeference {
            crs,
            east_offset: 0.0,
            north_offset: 0.0,
        },
    )
    .map_err(IngestError::ParseError)?;
    let origin = [12, 13, 14].map(|index| frame.east_north_up_to_ecef[index]);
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
        source_point: Some(frame.source_origin),
    })
}
