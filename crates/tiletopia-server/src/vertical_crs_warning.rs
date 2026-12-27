use tiletopia_core::crs::{ReprojError, SourcePoint};
use tiletopia_core::height_axis::HeightAxis;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum HeightSource {
    Terrain,
    LandXml,
    Ifc,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum VerticalCrs {
    Named,
    NamedInSomeTerrainFiles,
    Missing(HeightSource),
    WithoutGrid {
        name: Option<String>,
        reason: String,
    },
}

impl VerticalCrs {
    pub(crate) fn of_terrain(is_named_in_each_file: &[bool]) -> Self {
        let named = |is_named: &bool| *is_named;
        if is_named_in_each_file.iter().all(named) {
            Self::Named
        } else if is_named_in_each_file.iter().any(named) {
            Self::NamedInSomeTerrainFiles
        } else {
            Self::Missing(HeightSource::Terrain)
        }
    }

    pub(crate) fn of_model(
        source_point: Option<&SourcePoint>,
        source: HeightSource,
    ) -> Result<Option<Self>, ReprojError> {
        let Some(point) = source_point else {
            return Ok(None);
        };
        let Some(axis) = HeightAxis::of(&point.crs)? else {
            return Ok(Some(Self::Missing(source)));
        };
        Ok(Some(match point.missing_geoid()? {
            None => Self::Named,
            Some(reason) => Self::WithoutGrid {
                name: axis.vertical_crs_name().map(str::to_string),
                reason,
            },
        }))
    }

    fn description(&self) -> String {
        match self {
            Self::Named => "names a vertical CRS".to_string(),
            Self::NamedInSomeTerrainFiles => {
                "names a vertical CRS in only some of its files".to_string()
            }
            Self::Missing(_) => "names no vertical CRS".to_string(),
            Self::WithoutGrid { reason, .. } => {
                format!("has heights that are not converted, because {reason}")
            }
        }
    }

    fn remedy(&self, side: &str) -> Option<String> {
        match self {
            Self::Named => None,
            Self::NamedInSomeTerrainFiles => Some(format!(
                "Upload the {side} again with a vertical CRS in each of its files."
            )),
            Self::Missing(HeightSource::Terrain) => Some(format!(
                "Upload the {side} again with a vertical CRS in its file, or with \
                 height_reference: wgs84 when its heights are above the ellipsoid, \
                 mean_sea_level when they are above the geoid."
            )),
            Self::Missing(HeightSource::LandXml) => Some(format!(
                "Upload the {side} again with a crs that has a vertical CRS too, such as \
                 EPSG:25832+7837."
            )),
            Self::Missing(HeightSource::Ifc) => Some(format!(
                "Export the {side} again with a map conversion to a CRS that has a vertical CRS \
                 too, such as EPSG:7415, and upload it."
            )),
            Self::WithoutGrid { .. } => Some(format!(
                "Add the grid for the {side} to the server, or upload the {side} in a vertical \
                 CRS whose grid the server has."
            )),
        }
    }
}

pub(crate) fn vertical_crs_warning(
    design: Option<&VerticalCrs>,
    ground: Option<&VerticalCrs>,
) -> Option<String> {
    use VerticalCrs::{Missing, Named, WithoutGrid};
    let (design, ground) = (design?, ground?);
    let is_comparable = match (design, ground) {
        (Named, Named) | (Missing(_), Missing(_)) => true,
        (WithoutGrid { name: design, .. }, WithoutGrid { name: ground, .. }) => design == ground,
        _ => false,
    };
    if is_comparable {
        return None;
    }
    let sentences = [
        Some(format!(
            "The design {}, and the ground {}.",
            design.description(),
            ground.description()
        )),
        Some(
            "So the heights of one can be above the geoid and those of the other above the \
             ellipsoid, tens of metres apart in most places, and the volumes are then wrong."
                .to_string(),
        ),
        design.remedy("design"),
        ground.remedy("ground"),
    ];
    Some(
        sentences
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_survey_whose_files_differ_is_compared_with_a_warning_whatever_the_other_is() {
        let some_files = VerticalCrs::of_terrain(&[true, false]);
        for other in [&[true, true][..], &[false], &[false, true]] {
            let other = VerticalCrs::of_terrain(other);
            let warning = vertical_crs_warning(Some(&some_files), Some(&other)).unwrap();
            assert!(warning.contains("only some of its files"), "{warning}");
            assert!(warning.contains("each of its files"), "{warning}");
        }
    }

    #[test]
    fn heights_left_in_one_vertical_crs_are_comparable_and_in_two_are_not() {
        let without_grid = |name: &str| VerticalCrs::WithoutGrid {
            name: Some(name.to_string()),
            reason: format!("{name} needs a grid"),
        };
        let warning = |ground: &str| {
            vertical_crs_warning(
                Some(&without_grid("NAP height")),
                Some(&without_grid(ground)),
            )
        };
        assert_eq!(warning("NAP height"), None);
        assert!(warning("DHHN2016 height").is_some());
    }
}
