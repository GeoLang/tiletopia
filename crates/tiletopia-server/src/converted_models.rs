use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::Asset;
use crate::dgn::DGN_EXTENSION;
use crate::elements::element_error;
use crate::ion_compat::IonError;
use crate::navisworks::NAVISWORKS_EXTENSIONS;
use crate::revit::REVIT_EXTENSION;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum ConvertedFrom {
    Revit,
    Navisworks,
    Dgn,
}

impl ConvertedFrom {
    pub(crate) fn of_extension(extension: &str) -> Option<Self> {
        if extension == REVIT_EXTENSION {
            Some(Self::Revit)
        } else if NAVISWORKS_EXTENSIONS.contains(&extension) {
            Some(Self::Navisworks)
        } else if extension == DGN_EXTENSION {
            Some(Self::Dgn)
        } else {
            None
        }
    }

    pub(crate) fn program(self) -> &'static str {
        match self {
            Self::Revit => "Revit",
            Self::Navisworks => "Navisworks",
            Self::Dgn => "DGN",
        }
    }
}

pub(crate) fn refuse_converted(asset: &Asset, action: &str) -> Result<(), IonError> {
    let (limit, replacement) = match asset.converted_from {
        None => return Ok(()),
        Some(ConvertedFrom::Revit) => (
            "some of its walls and doors can be tens of centimetres off",
            "Revit's IFC export",
        ),
        Some(ConvertedFrom::Navisworks) => (
            "it has the surfaces of its elements but not their solids",
            "an IFC of the model",
        ),
        Some(ConvertedFrom::Dgn) => (
            "its shapes were not checked against another program and parts can be missing",
            "an IFC of the model",
        ),
    };
    let program = asset.converted_from.map_or("", ConvertedFrom::program);
    Err(element_error(
        StatusCode::CONFLICT,
        "CONVERTED_MODEL",
        format!(
            "asset {} was converted from a {program} file, and {limit}, so {action}. Upload {replacement} as a new version",
            asset.id
        ),
    ))
}
