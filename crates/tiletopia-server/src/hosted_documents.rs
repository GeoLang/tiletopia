use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path as FilePath};
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use quick_xml::events::Event;
use serde::Deserializer;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use uuid::Uuid;

use crate::imagery::{ImageryForm, PreparedUpload};
use crate::upload::{MAX_UPLOAD_BYTES, lowercase_extension};
use crate::zip_unpack::open_zip;
use crate::{AppState, AssetType};

pub(crate) const DOCUMENT_DIRECTORY: &str = "data";
const KML_DOCUMENT: &str = "doc.kml";
const KMZ_DOCUMENT: &str = "doc.kmz";
pub(crate) const GEOJSON_DOCUMENT: &str = "doc.geojson";
pub(crate) const CLIPPING_POLYGON_DOCUMENT: &str = "clipping-polygon.geojson";

pub fn hosted_document_routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/v1/assets/{id}/documents/{*path}", get(get_document))
}

pub(crate) fn may_host(extension: &str) -> bool {
    matches!(extension, "kml" | "kmz" | "geojson" | "json" | "topojson")
}

pub(crate) fn document_path(
    data_dir: &FilePath,
    asset_id: Uuid,
    asset_type: &AssetType,
) -> Option<String> {
    let directory = data_dir.join(asset_id.to_string()).join(DOCUMENT_DIRECTORY);
    let names: &[&str] = match asset_type {
        AssetType::Kml => &[KML_DOCUMENT, KMZ_DOCUMENT],
        AssetType::Geojson => &[GEOJSON_DOCUMENT, CLIPPING_POLYGON_DOCUMENT],
        _ => &[],
    };
    names
        .iter()
        .find(|name| directory.join(name).is_file())
        .map(|name| format!("/api/v1/assets/{asset_id}/documents/{name}"))
}

fn content_type(path: &FilePath) -> &'static str {
    match lowercase_extension(path).as_str() {
        "kml" => "application/vnd.google-earth.kml+xml",
        "kmz" => "application/vnd.google-earth.kmz",
        "geojson" => "application/geo+json",
        "json" | "topojson" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "dae" => "model/vnd.collada+xml",
        "gltf" => "model/gltf+json",
        "glb" => "model/gltf-binary",
        _ => "application/octet-stream",
    }
}

async fn get_document(
    State(state): State<Arc<AppState>>,
    Path((id, path)): Path<(Uuid, String)>,
) -> Result<Response, StatusCode> {
    let relative_path = FilePath::new(&path);
    let stays_inside = !path.contains('\\')
        && relative_path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if !stays_inside {
        return Err(StatusCode::BAD_REQUEST);
    }
    let asset = state
        .db
        .get_asset(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if !matches!(asset.asset_type, AssetType::Kml | AssetType::Geojson) {
        return Err(StatusCode::NOT_FOUND);
    }
    let stored_path = state
        .data_dir
        .join(id.to_string())
        .join(DOCUMENT_DIRECTORY)
        .join(relative_path);
    if !stored_path.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    let file = tokio::fs::File::open(&stored_path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    Ok((
        [
            (header::CONTENT_TYPE, content_type(relative_path)),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            // browsers run scripts in an XML document opened by its own URL
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox",
            ),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(file)),
    )
        .into_response())
}

fn check_kml(document: impl BufRead) -> Result<(), String> {
    let mut reader = quick_xml::Reader::from_reader(document);
    let mut buffer = Vec::new();
    let mut open_elements = 0u64;
    let mut root = None;
    loop {
        buffer.clear();
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| format!("not KML, which is XML: {error}"))?;
        match event {
            Event::Start(start) => {
                root.get_or_insert_with(|| start.local_name().as_ref().to_vec());
                open_elements += 1;
            }
            Event::Empty(start) => {
                root.get_or_insert_with(|| start.local_name().as_ref().to_vec());
            }
            Event::End(_) => open_elements -= 1,
            Event::Eof => break,
            _ => {}
        }
    }
    if open_elements > 0 {
        return Err("the KML ends before its last element is closed".to_string());
    }
    match root.as_deref() {
        Some(b"kml") => Ok(()),
        Some(other) => Err(format!(
            "the root element is {}, and a KML document's is kml",
            String::from_utf8_lossy(other)
        )),
        None => Err("not KML, it holds no XML element".to_string()),
    }
}

fn check_kmz(path: &FilePath) -> Result<(), String> {
    let mut archive = open_zip(path)?.archive;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("zip entry {index}: {error}"))?;
        let name = entry
            .name()
            .map_err(|error| format!("zip entry {index}: {error}"))?
            .into_owned();
        // cesium's KmlDataSource draws the first .kml of the archive
        if lowercase_extension(FilePath::new(&name)) == "kml" {
            return check_kml(BufReader::new(entry.take(MAX_UPLOAD_BYTES as u64)))
                .map_err(|reason| format!("{name}: {reason}"));
        }
    }
    Err("the KMZ holds no .kml".to_string())
}

struct TypeMember;

impl<'de> Visitor<'de> for TypeMember {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a GeoJSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Option<String>, A::Error> {
        let mut kind = None;
        while let Some(name) = members.next_key::<String>()? {
            if name == "type" {
                kind = Some(members.next_value()?);
            } else {
                members.next_value::<IgnoredAny>()?;
            }
        }
        Ok(kind)
    }
}

// the types cesium's GeoJsonDataSource draws
const GEOJSON_TYPES: [&str; 10] = [
    "FeatureCollection",
    "Feature",
    "Point",
    "MultiPoint",
    "LineString",
    "MultiLineString",
    "Polygon",
    "MultiPolygon",
    "GeometryCollection",
    "Topology",
];

fn check_geojson(document: impl Read) -> Result<(), String> {
    let mut deserializer = serde_json::Deserializer::from_reader(document);
    let kind = deserializer
        .deserialize_map(TypeMember)
        .and_then(|kind| deserializer.end().map(|()| kind))
        .map_err(|error| format!("not GeoJSON: {error}"))?
        .ok_or("the GeoJSON object has no type")?;
    if !GEOJSON_TYPES.contains(&kind.as_str()) {
        return Err(format!("type {kind} is not a GeoJSON or TopoJSON type"));
    }
    Ok(())
}

pub(crate) fn prepare(
    input_path: &FilePath,
    asset_dir: &FilePath,
    form: &ImageryForm,
    requested: &str,
) -> Result<PreparedUpload, String> {
    let extension = lowercase_extension(input_path);
    if form.crs.is_some() {
        return Err(
            "crs applies to a file that is tiled, and a hosted document is served unchanged"
                .to_string(),
        );
    }
    let open = || {
        File::open(input_path)
            .map(BufReader::new)
            .map_err(|error| format!("could not read the upload: {error}"))
    };
    let (asset_type, document_name) = match (requested, extension.as_str()) {
        ("kml", "kml") => {
            check_kml(open()?)?;
            (AssetType::Kml, KML_DOCUMENT)
        }
        ("kml", "kmz") => {
            check_kmz(input_path)?;
            (AssetType::Kml, KMZ_DOCUMENT)
        }
        ("geojson", "geojson" | "json" | "topojson") => {
            check_geojson(open()?)?;
            (AssetType::Geojson, GEOJSON_DOCUMENT)
        }
        _ => {
            return Err(format!(
                "asset_type {requested}: a {extension} upload is tiled without the field, asset_type kml hosts a kml or kmz and asset_type geojson a geojson, json or topojson"
            ));
        }
    };
    let input_dir = input_path
        .parent()
        .expect("an upload is inside its input directory");
    std::fs::rename(input_path, input_path.with_file_name(document_name))
        .and_then(|()| std::fs::rename(input_dir, asset_dir.join(DOCUMENT_DIRECTORY)))
        .map_err(|error| format!("could not store the document: {error}"))?;
    Ok(PreparedUpload {
        asset_type,
        tiles_ready: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_kml_document_passes_and_anything_else_is_refused_with_its_reason() {
        check_kml(&b"<?xml version=\"1.0\"?><kml xmlns=\"http://www.opengis.net/kml/2.2\"><Placemark/></kml>"[..])
            .unwrap();
        for (text, named) in [
            ("<gpx><wpt/></gpx>", "gpx"),
            ("<kml><Placemark></kml>", "not KML"),
            ("<kml><Placemark>", "ends before"),
            ("plain text", "no XML element"),
        ] {
            let error = check_kml(text.as_bytes()).unwrap_err();
            assert!(error.contains(named), "{text}: {error}");
        }
    }

    #[test]
    fn a_geojson_or_topojson_object_passes_and_any_other_json_is_refused() {
        for text in [
            r#"{"features":[],"type":"FeatureCollection"}"#,
            r#"{"type":"Topology","objects":{},"arcs":[]}"#,
        ] {
            check_geojson(text.as_bytes()).unwrap();
        }
        for (text, named) in [
            ("[1]", "not GeoJSON"),
            (r#"{"features":[]}"#, "no type"),
            (r#"{"type":"CityJSON"}"#, "CityJSON"),
            (r#"{"type":"Point"} trailing"#, "trailing"),
        ] {
            let error = check_geojson(text.as_bytes()).unwrap_err();
            assert!(error.contains(named), "{text}: {error}");
        }
    }
}
