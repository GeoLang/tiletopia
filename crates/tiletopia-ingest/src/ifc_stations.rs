use crate::IngestError;
use ifc_lite_core::{
    DecodedEntity, EntityDecoder, EntityScanner, IfcType, SchemaVersion, build_entity_index,
    keyword_eq, slot,
};
use std::collections::HashMap;

pub struct NamedStation {
    pub express_id: u32,
    pub name: Option<String>,
    pub distance_metres: Option<f64>,
    pub value_metres: Option<f64>,
    pub values_decrease: bool,
}

pub struct NamedStations {
    pub length_unit_metres: f64,
    pub by_alignment: HashMap<u32, Vec<NamedStation>>,
}

fn parse_error(error: impl std::fmt::Display) -> IngestError {
    IngestError::ParseError(error.to_string())
}

pub fn named_stations(source: &[u8]) -> Result<NamedStations, IngestError> {
    let mut nests = Vec::new();
    let mut property_relations = Vec::new();
    let mut scanner = EntityScanner::new(source);
    while let Some((id, keyword, _, _)) = scanner.next_entity() {
        if keyword_eq(keyword, "IFCRELNESTS") {
            nests.push(id);
        } else if keyword_eq(keyword, "IFCRELDEFINESBYPROPERTIES") {
            property_relations.push(id);
        }
    }
    let mut decoder = EntityDecoder::with_index(source, build_entity_index(source));
    let length_unit_metres = decoder.length_unit_scale();
    let mut by_alignment: HashMap<u32, Vec<NamedStation>> = HashMap::new();
    for id in nests {
        let relation = decoder.decode_by_id(id).map_err(parse_error)?;
        let Some(alignment) = relation.ref_at(slot::IfcRelNests::RELATING_OBJECT) else {
            continue;
        };
        if decoder
            .decode_by_id(alignment)
            .map_err(parse_error)?
            .ifc_type
            != IfcType::IfcAlignment
        {
            continue;
        }
        for nested in relation
            .ref_list_at(slot::IfcRelNests::RELATED_OBJECTS)
            .unwrap_or_default()
        {
            let referent = decoder.decode_by_id(nested).map_err(parse_error)?;
            if referent.ifc_type != IfcType::IfcReferent {
                continue;
            }
            let distance = distance_along_curve(&mut decoder, &referent)?;
            by_alignment
                .entry(alignment)
                .or_default()
                .push(NamedStation {
                    express_id: nested,
                    name: referent
                        .string_at(slot::IfcReferent::NAME)
                        .map(str::to_owned),
                    distance_metres: distance.map(|distance| distance * length_unit_metres),
                    value_metres: None,
                    values_decrease: false,
                });
        }
    }
    if by_alignment.is_empty() {
        return Ok(NamedStations {
            length_unit_metres,
            by_alignment,
        });
    }
    let stationing = stationing_properties(&mut decoder, &property_relations)?;
    for stations in by_alignment.values_mut() {
        // Pset_Stationing's HasIncreasingStation applies to the referents nested after it too
        let mut values_decrease = false;
        for station in stations {
            if let Some(properties) = stationing.get(&station.express_id) {
                station.value_metres = properties.station.map(|value| value * length_unit_metres);
                if let Some(increasing) = properties.has_increasing_station {
                    values_decrease = !increasing;
                }
            }
            station.values_decrease = values_decrease;
        }
    }
    Ok(NamedStations {
        length_unit_metres,
        by_alignment,
    })
}

fn distance_along_curve(
    decoder: &mut EntityDecoder<'_>,
    referent: &DecodedEntity,
) -> Result<Option<f64>, IngestError> {
    let Some(placement) = referent.ref_at(slot::IfcReferent::OBJECT_PLACEMENT) else {
        return Ok(None);
    };
    let placement = decoder.decode_by_id(placement).map_err(parse_error)?;
    if placement.ifc_type != IfcType::IfcLinearPlacement {
        return Ok(None);
    }
    let relative_placement = decoder
        .slot_or(
            slot::IfcLinearPlacement::RELATIVE_PLACEMENT,
            SchemaVersion::Ifc4x3,
        )
        .and_then(|slot| placement.ref_at(slot));
    let Some(axis) = relative_placement else {
        return Ok(None);
    };
    let axis = decoder.decode_by_id(axis).map_err(parse_error)?;
    if axis.ifc_type != IfcType::IfcAxis2PlacementLinear {
        return Ok(None);
    }
    let Some(location) = axis.ref_at(slot::IfcAxis2PlacementLinear::LOCATION) else {
        return Ok(None);
    };
    let location = decoder.decode_by_id(location).map_err(parse_error)?;
    if location.ifc_type != IfcType::IfcPointByDistanceExpression {
        return Ok(None);
    }
    // DistanceAlong is an IfcLengthMeasure or a curve parameter
    Ok(location
        .attr(slot::IfcPointByDistanceExpression::DISTANCE_ALONG)
        .and_then(|distance| distance.as_typed())
        .filter(|(measure, _)| keyword_eq(measure, "IFCLENGTHMEASURE"))
        .and_then(|(_, distance)| distance.as_float())
        .filter(|distance| distance.is_finite()))
}

struct StationingProperties {
    station: Option<f64>,
    has_increasing_station: Option<bool>,
}

fn stationing_properties(
    decoder: &mut EntityDecoder<'_>,
    property_relations: &[u32],
) -> Result<HashMap<u32, StationingProperties>, IngestError> {
    let mut by_referent = HashMap::new();
    for id in property_relations {
        let relation = decoder.decode_by_id(*id).map_err(parse_error)?;
        let definitions = relation
            .get_refs(slot::IfcRelDefinesByProperties::RELATING_PROPERTY_DEFINITION.index())
            .unwrap_or_default();
        for definition in definitions {
            let set = decoder.decode_by_id(definition).map_err(parse_error)?;
            if set.ifc_type != IfcType::IfcPropertySet
                || set.string_at(slot::IfcPropertySet::NAME) != Some("Pset_Stationing")
            {
                continue;
            }
            let mut station = None;
            let mut has_increasing_station = None;
            for property in set
                .ref_list_at(slot::IfcPropertySet::HAS_PROPERTIES)
                .unwrap_or_default()
            {
                let property = decoder.decode_by_id(property).map_err(parse_error)?;
                if property.ifc_type != IfcType::IfcPropertySingleValue {
                    continue;
                }
                let value = property.attr(slot::IfcPropertySingleValue::NOMINAL_VALUE);
                match property.string_at(slot::IfcPropertySingleValue::NAME) {
                    Some("Station") => {
                        station = value
                            .and_then(|value| value.as_float())
                            .filter(|value| value.is_finite());
                    }
                    Some("HasIncreasingStation") => {
                        has_increasing_station = value.and_then(|value| value.as_bool());
                    }
                    _ => {}
                }
            }
            for referent in relation
                .ref_list_at(slot::IfcRelDefinesByProperties::RELATED_OBJECTS)
                .unwrap_or_default()
            {
                by_referent.insert(
                    referent,
                    StationingProperties {
                        station,
                        has_increasing_station,
                    },
                );
            }
        }
    }
    Ok(by_referent)
}
