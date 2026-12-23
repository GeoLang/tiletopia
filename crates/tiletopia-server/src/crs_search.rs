use std::sync::OnceLock;

use axum::http::Uri;
use axum::response::Json;
use projicio_core::registry::{ObjectNameTable, crs_and_vertical_datum_names};
use serde::Serialize;

use crate::ion_account::{QueryParameters, bad_request};
use crate::ion_compat::{AssetReader, IonError};

const MOST_RESULTS: usize = 200;
const MAX_SEARCH_CHARS: usize = 200;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FoundCrs {
    name: String,
    description: &'static str,
    epsg: u32,
}

struct KnownCrs {
    epsg: u32,
    official_name: &'static str,
    lowercase_names: String,
}

fn places_models(table: ObjectNameTable) -> bool {
    match table {
        ObjectNameTable::ProjectedCrs
        | ObjectNameTable::Geographic2dCrs
        | ObjectNameTable::Geographic3dCrs
        | ObjectNameTable::GeocentricCrs
        | ObjectNameTable::CompoundCrs => true,
        ObjectNameTable::VerticalCrs
        | ObjectNameTable::VerticalDatum
        | ObjectNameTable::OtherGeodeticCrs => false,
    }
}

fn known_crs() -> &'static [KnownCrs] {
    static KNOWN: OnceLock<Vec<KnownCrs>> = OnceLock::new();
    KNOWN.get_or_init(|| {
        let mut records: Vec<_> = crs_and_vertical_datum_names()
            .iter()
            .filter(|record| {
                record.auth_name == "EPSG" && !record.deprecated && places_models(record.table)
            })
            .filter_map(|record| Some((record.code.parse::<u32>().ok()?, record)))
            .collect();
        records.sort_by_key(|(epsg, record)| (*epsg, record.is_alias));
        records
            .chunk_by(|(first, _), (second, _)| first == second)
            .map(|names| KnownCrs {
                epsg: names[0].0,
                official_name: names[0].1.name,
                lowercase_names: names
                    .iter()
                    .map(|(_, record)| record.name.to_lowercase())
                    .collect::<Vec<_>>()
                    .join("\n"),
            })
            .collect()
    })
}

fn matching_crs(search: &str) -> Vec<FoundCrs> {
    let keywords: Vec<String> = search.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<(bool, &KnownCrs)> = known_crs()
        .iter()
        .filter(|crs| {
            let code = crs.epsg.to_string();
            keywords
                .iter()
                .all(|keyword| crs.lowercase_names.contains(keyword) || code.starts_with(keyword))
        })
        .map(|crs| (crs.epsg.to_string() != search.trim(), crs))
        .collect();
    found.sort_by_key(|(is_partial, crs)| (*is_partial, crs.epsg));
    found
        .into_iter()
        .take(MOST_RESULTS)
        .map(|(_, crs)| FoundCrs {
            name: format!("EPSG:{}", crs.epsg),
            description: crs.official_name,
            epsg: crs.epsg,
        })
        .collect()
}

pub(crate) async fn search(
    _caller: AssetReader,
    uri: Uri,
) -> Result<Json<Vec<FoundCrs>>, IonError> {
    let parameters = QueryParameters::from_uri(&uri)?;
    let search = parameters.one("search").unwrap_or_default();
    if search.chars().count() > MAX_SEARCH_CHARS {
        return Err(bad_request(format!(
            "search takes {MAX_SEARCH_CHARS} characters at most"
        )));
    }
    Ok(Json(matching_crs(search)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ions_documented_example_is_found_by_code_and_by_name() {
        let by_code = matching_crs("7856");
        assert_eq!(
            serde_json::json!(by_code[0]),
            serde_json::json!({
                "name": "EPSG:7856", "description": "GDA2020 / MGA zone 56", "epsg": 7856
            })
        );
        let by_name = matching_crs("gda2020 mga 56");
        assert!(by_name.iter().any(|crs| crs.epsg == 7856), "{by_name:?}");
    }

    #[test]
    fn deprecated_and_vertical_systems_are_left_out_and_the_answer_is_capped() {
        // 2036 is a deprecated projected CRS, 5773 is the EGM96 height
        for code in ["2036", "5773"] {
            assert!(
                matching_crs(code)
                    .iter()
                    .all(|crs| crs.epsg.to_string() != code),
                "{code}"
            );
        }
        assert_eq!(matching_crs("").len(), MOST_RESULTS);
        assert!(matching_crs("no such system").is_empty());
    }
}
