use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use geoplumb::caps::Crs;
use geoplumb::elements::{
    Geodatabase, feature_tables, filegdb_layers, geojson_crs, read_filegdb_layer, read_geopackage,
    read_kml, read_shapefile,
};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sqlx::{AssertSqlSafe, Connection};
use tiletopia_core::crs::{Coord3D, CrsDef, Route, Transformer};
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_core::vector_tiler::{
    LonLat, VectorFeature, VectorGeometry, VectorLayer, tile_vector_layers,
};
use tiletopia_ingest::crs_detect::parse_epsg_code;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry, read_geojson};
use topoi_core::{Coord, LineString, Polygon};

use crate::asset_failure::AssetFailure;
use crate::base_terrain::{TerrainAccess, TerrainSurface};
use crate::db::ModelPlacement;
use crate::external_tiler::tile_vector_files;
use crate::job_queue::TiledAsset;
use crate::kml_ground::kml_on_terrain;
use crate::upload::lowercase_extension;
use crate::zip_unpack::unpack_zip;

const READABLE_FILES_DIR: &str = "readable-files";

// projected corners of the whole earth come back a rounding error past 180 or 90 degrees
const GLOBE_EDGE_TOLERANCE_DEGREES: f64 = 1e-9;

struct SourceLayers {
    layers: Vec<VectorLayer>,
    notes: Vec<String>,
    // mago-3d-tiler extrudes polygons by their height attribute and draws KML models
    needs_external_tiler: bool,
    extrudes_polygons: bool,
    most_bytes: u64,
}

impl SourceLayers {
    fn new(most_bytes: u64) -> Self {
        Self {
            layers: Vec::new(),
            notes: Vec::new(),
            needs_external_tiler: false,
            extrudes_polygons: false,
            most_bytes,
        }
    }

    fn push(
        &mut self,
        name: String,
        features: FeatureCollection,
        crs: Crs,
    ) -> Result<(), AssetFailure> {
        let mut layer = LayerBuilder::new(name, crs)?;
        for feature in features.features {
            layer.push(feature)?;
        }
        self.push_built(layer)
    }

    fn push_built(&mut self, layer: LayerBuilder) -> Result<(), AssetFailure> {
        let LayerBuilder {
            name,
            columns,
            mut features,
            feature_count,
            is_extruded,
            ..
        } = layer;
        let empty_features = feature_count - features.len();
        if empty_features > 0 {
            self.notes.push(format!(
                "{empty_features} of the {feature_count} features of layer {name} have no geometry"
            ));
        }
        let mut property_names = vec![String::new(); columns.len()];
        for (property, column) in columns {
            property_names[column] = property;
        }
        // features that each name different properties fill a square table with nulls
        let cells = features.len() as u64 * property_names.len() as u64;
        check_held_bytes(
            cells * size_of::<Value>() as u64,
            self.most_bytes,
            &format!("the property table of layer {name}"),
        )?;
        for feature in &mut features {
            feature.properties.resize(property_names.len(), Value::Null);
        }
        self.needs_external_tiler |= is_extruded && self.extrudes_polygons;
        self.layers.push(VectorLayer {
            name,
            property_names,
            features,
        });
        Ok(())
    }
}

fn unreadable(error: impl std::fmt::Display) -> AssetFailure {
    AssetFailure::UploadedData(error.to_string())
}

fn stored_bytes(path: &Path) -> Result<u64, AssetFailure> {
    let in_file = |error: std::io::Error| {
        AssetFailure::from(error).prefixed(format!("could not read {}", path.display()))
    };
    let metadata = std::fs::metadata(path).map_err(in_file)?;
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path).map_err(in_file)? {
        total += entry
            .and_then(|entry| entry.metadata())
            .map_err(in_file)?
            .len();
    }
    Ok(total)
}

fn check_held_bytes(held_bytes: u64, most_bytes: u64, what: &str) -> Result<(), AssetFailure> {
    if held_bytes > most_bytes {
        return Err(AssetFailure::UploadedData(format!(
            "{what} takes about {held_bytes} bytes of memory to read, past the {most_bytes} of this tiling job: split it, or build a vector tileset from it with POST /api/v1/tilesets"
        )));
    }
    Ok(())
}

fn upload_crs(crs: Option<&str>) -> Result<Option<Crs>, AssetFailure> {
    crs.map(|crs| {
        let code = parse_epsg_code(crs).ok_or_else(|| {
            AssetFailure::UploadedData(format!(
                "crs {crs}: vector files take an EPSG code, such as EPSG:32632"
            ))
        })?;
        Crs::from_epsg(code).map_err(unreadable)
    })
    .transpose()
}

fn layer_name(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

// natural earth's populated places, 1,005,854 attributes, peaked at 317 bytes each from a shapefile and 273 from a geopackage
const BYTES_HELD_PER_ATTRIBUTE: u64 = 300;
// census rails, 112,760 lines in a geodatabase, peaked at 5.9 per byte of file beside their attributes
const BYTES_HELD_PER_BINARY_BYTE: u64 = 6;

fn dbf_attribute_count(dbf: &Path) -> Result<u64, AssetFailure> {
    let mut header = [0u8; 12];
    std::fs::File::open(dbf)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|error| {
            AssetFailure::from(error).prefixed(format!("could not read {}", dbf.display()))
        })?;
    // dbf headers hold the record count at byte 4 and their own length at byte 8, with 32 bytes a field
    let records = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let header_bytes = u16::from_le_bytes([header[8], header[9]]);
    Ok(u64::from(records) * u64::from(header_bytes / 32))
}

pub(crate) fn sidecar(path: &Path, extension: &str) -> Option<PathBuf> {
    [extension.to_string(), extension.to_uppercase()]
        .iter()
        .map(|extension| path.with_extension(extension))
        .find(|sidecar| sidecar.is_file())
}

fn shapefile_bytes_held(path: &Path) -> Result<u64, AssetFailure> {
    let dbf = sidecar(path, "dbf").ok_or_else(|| {
        AssetFailure::UploadedData("the shapefile has no .dbf beside it".to_string())
    })?;
    Ok(stored_bytes(path)? * BYTES_HELD_PER_BINARY_BYTE
        + stored_bytes(&dbf)?
        + dbf_attribute_count(&dbf)? * BYTES_HELD_PER_ATTRIBUTE)
}

fn read_shapefile_layer(
    path: &Path,
    upload_crs: Option<&Crs>,
    source: &mut SourceLayers,
) -> Result<(), AssetFailure> {
    let crs = match sidecar(path, "prj") {
        Some(_) => None,
        None => upload_crs.cloned(),
    };
    let (features, crs) = read_shapefile(path, crs).map_err(unreadable)?;
    source.push(layer_name(path), features, crs)
}

fn geodatabase_bytes_held(path: &Path) -> Result<u64, AssetFailure> {
    let geodatabase = Geodatabase::open(path).map_err(unreadable)?;
    let attributes: u64 = geodatabase
        .layers()
        .iter()
        .filter_map(|name| geodatabase.table(name).ok())
        .filter(|table| table.geometry.is_some())
        .map(|table| table.row_count() as u64 * table.fields.len() as u64)
        .sum();
    Ok(stored_bytes(path)? * BYTES_HELD_PER_BINARY_BYTE + attributes * BYTES_HELD_PER_ATTRIBUTE)
}

fn read_geodatabase(
    path: &Path,
    upload_crs: Option<&Crs>,
    source: &mut SourceLayers,
) -> Result<(), AssetFailure> {
    let layers_before = source.layers.len();
    let mut unread = Vec::new();
    for name in filegdb_layers(path).map_err(unreadable)? {
        let layer = match read_filegdb_layer(path, &name) {
            Ok(layer) => layer,
            Err(error) => {
                unread.push(format!("layer {name} is not read: {error}"));
                continue;
            }
        };
        if layer.ogr_geometry_type == "None" {
            continue;
        }
        let Some(crs) = layer.crs.or_else(|| upload_crs.cloned()) else {
            unread.push(format!(
                "layer {name} is not read: it names no coordinate reference system, so upload it with crs, such as EPSG:32632"
            ));
            continue;
        };
        source.push(name, layer.collection, crs)?;
    }
    if source.layers.len() == layers_before {
        return Err(AssetFailure::UploadedData(match unread.is_empty() {
            true => "the file geodatabase has no feature class".to_string(),
            false => unread.join(". "),
        }));
    }
    source.notes.extend(unread);
    Ok(())
}

async fn geopackage_attribute_count(path: &Path, table: &str) -> Result<Option<u64>, sqlx::Error> {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true);
    let mut connection = sqlx::SqliteConnection::connect_with(&options).await?;
    let kind: Option<String> =
        sqlx::query_scalar("SELECT type FROM sqlite_master WHERE name = ? COLLATE NOCASE")
            .bind(table)
            .fetch_optional(&mut connection)
            .await?;
    // sqlite views can hold a recursive query with no end
    if kind.as_deref() != Some("table") {
        return Ok(None);
    }
    let quoted = table.replace('"', "\"\"");
    let rows: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT COUNT(*) FROM \"{quoted}\"")))
        .fetch_one(&mut connection)
        .await?;
    let columns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?)")
        .bind(table)
        .fetch_one(&mut connection)
        .await?;
    connection.close().await?;
    Ok(Some(rows as u64 * columns as u64))
}

fn geopackage_bytes_held(path: &Path) -> Result<u64, AssetFailure> {
    let runtime = tokio::runtime::Handle::current();
    let mut attributes = 0;
    for name in feature_tables(path).map_err(unreadable)? {
        attributes += runtime
            .block_on(geopackage_attribute_count(path, &name))
            .map_err(|error| unreadable(format!("table {name}: {error}")))?
            .ok_or_else(|| {
                AssetFailure::UploadedData(format!(
                    "{name} is a view or is missing, and only the tables of a GeoPackage are read"
                ))
            })?;
    }
    Ok(stored_bytes(path)? * BYTES_HELD_PER_BINARY_BYTE + attributes * BYTES_HELD_PER_ATTRIBUTE)
}

fn read_geopackage_layers(
    path: &Path,
    upload_crs: Option<&Crs>,
    source: &mut SourceLayers,
) -> Result<(), AssetFailure> {
    let names = feature_tables(path).map_err(unreadable)?;
    if names.is_empty() {
        return Err(AssetFailure::UploadedData(
            "the GeoPackage has no feature table".to_string(),
        ));
    }
    for name in names {
        let (features, crs) = read_geopackage(path, Some(&name), None).map_err(unreadable)?;
        let crs = crs.or_else(|| upload_crs.cloned()).ok_or_else(|| {
            AssetFailure::UploadedData(format!(
                "table {name} names no coordinate reference system: upload it with crs, such as EPSG:32632"
            ))
        })?;
        source.push(name, features, crs)?;
    }
    Ok(())
}

// natural earth's roads peaked at 4.2 per byte and its populated places at 7
const BYTES_HELD_PER_GEOJSON_BYTE: u64 = 8;

#[derive(Deserialize)]
struct GeoJsonFeatures<'text> {
    #[serde(borrow)]
    features: Vec<&'text RawValue>,
}

fn read_geojson_layer(
    path: &Path,
    upload_crs: Option<&Crs>,
    source: &mut SourceLayers,
) -> Result<(), AssetFailure> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| AssetFailure::from(error).prefixed("could not read the GeoJSON"))?;
    let crs = match upload_crs {
        Some(crs) => crs.clone(),
        None => geojson_crs(&text).map_err(unreadable)?,
    };
    let mut layer = LayerBuilder::new(layer_name(path), crs)?;
    // a document without features is one feature or one geometry
    let features = match serde_json::from_str::<GeoJsonFeatures>(&text) {
        Ok(collection) => collection
            .features
            .iter()
            .map(|feature| feature.get())
            .collect(),
        Err(_) => vec![text.as_str()],
    };
    for feature in features {
        for mut feature in read_geojson(feature).map_err(unreadable)?.features {
            // gdal lists a GeoJSON feature's id as an id field too, unless a property has that name
            if let Some(id) = feature.id.take() {
                feature
                    .properties
                    .entry("id".to_string())
                    .or_insert(id.into());
            }
            layer.push(feature)?;
        }
    }
    source.push_built(layer)
}

// natural earth's roads peaked at 11.8 per byte and its populated places at 14.9
const BYTES_HELD_PER_KML_BYTE: u64 = 15;

fn places_models(kml: &[u8]) -> bool {
    [b"<Model>".as_slice(), b"<Model "]
        .iter()
        .any(|tag| kml.windows(tag.len()).any(|window| window == *tag))
}

fn unpacked_kml(kmz: &Path, unpacked_dir: &Path) -> Result<PathBuf, AssetFailure> {
    let unpacked = unpack_zip(kmz, unpacked_dir, |_| Ok(()))?;
    // the kmz specification reads the first .kml of the archive
    let kml = unpacked
        .relative_paths
        .iter()
        .find(|path| lowercase_extension(path) == "kml")
        .ok_or_else(|| AssetFailure::UploadedData("the KMZ holds no .kml".to_string()))?;
    Ok(unpacked_dir.join(kml))
}

fn read_kml_layers(path: &Path, source: &mut SourceLayers) -> Result<(), AssetFailure> {
    let text = std::fs::read(path)
        .map_err(|error| AssetFailure::from(error).prefixed("could not read the KML"))?;
    if places_models(&text) {
        source.needs_external_tiler = true;
        return Ok(());
    }
    drop(text);
    let file = read_kml(path).map_err(unreadable)?;
    for name in file.layer_names() {
        let layer = file.read_layer(&name).map_err(unreadable)?;
        source.push(name, layer.features, Crs::wgs84())?;
    }
    Ok(())
}

struct LonLatRoute {
    route: Route,
    crs: Crs,
}

impl LonLatRoute {
    fn new(crs: Crs) -> Result<Self, AssetFailure> {
        let source = match crs.epsg() {
            Some(code) => CrsDef::Epsg(code),
            None => CrsDef::Wkt(crs.transform_input().into_owned()),
        };
        let route = Transformer::new(source, CrsDef::Epsg(4326))
            .route()
            .map_err(|error| {
                AssetFailure::UploadedData(format!("{crs} cannot be reprojected: {error}"))
            })?;
        Ok(Self { route, crs })
    }

    fn position(&self, coord: &Coord) -> Result<LonLat, String> {
        let (x, y) = (coord.x, coord.y);
        let placed = self
            .route
            .apply(Coord3D { x, y, z: 0.0 })
            .map_err(|error| format!("the position {x}, {y} in {}: {error}", self.crs))?;
        let is_on_the_globe = placed.x.abs() <= 180.0 + GLOBE_EDGE_TOLERANCE_DEGREES
            && placed.y.abs() <= 90.0 + GLOBE_EDGE_TOLERANCE_DEGREES;
        if !is_on_the_globe {
            return Err(format!(
                "the position {x}, {y} in {} is {}, {} in degrees, which is off the globe",
                self.crs, placed.x, placed.y
            ));
        }
        Ok([placed.x.clamp(-180.0, 180.0), placed.y.clamp(-90.0, 90.0)])
    }

    fn positions(&self, coords: &[Coord]) -> Result<Vec<LonLat>, String> {
        coords.iter().map(|coord| self.position(coord)).collect()
    }

    fn line(&self, line: &LineString) -> Result<Vec<LonLat>, String> {
        self.positions(line.coords())
    }

    fn polygon(&self, polygon: &Polygon) -> Result<Vec<Vec<LonLat>>, String> {
        std::iter::once(polygon.exterior())
            .chain(polygon.interiors())
            .map(|ring| self.positions(ring.coords()))
            .collect()
    }

    fn push(
        &self,
        geometry: &FeatureGeometry,
        flattened: &mut VectorGeometry,
    ) -> Result<(), String> {
        match geometry {
            FeatureGeometry::Point(point) => flattened.points.push(self.position(&point.0)?),
            FeatureGeometry::MultiPoint(points) => {
                for point in points.points() {
                    flattened.points.push(self.position(&point.0)?);
                }
            }
            FeatureGeometry::LineString(line) => flattened.lines.push(self.line(line)?),
            FeatureGeometry::MultiLineString(lines) => {
                for line in lines.linestrings() {
                    flattened.lines.push(self.line(line)?);
                }
            }
            FeatureGeometry::Polygon(polygon) => flattened.polygons.push(self.polygon(polygon)?),
            FeatureGeometry::MultiPolygon(polygons) => {
                for polygon in polygons.polygons() {
                    flattened.polygons.push(self.polygon(polygon)?);
                }
            }
            FeatureGeometry::GeometryCollection(members) => {
                for member in members {
                    self.push(member, flattened)?;
                }
            }
        }
        Ok(())
    }
}

struct LayerBuilder {
    name: String,
    route: LonLatRoute,
    columns: HashMap<String, usize>,
    features: Vec<VectorFeature>,
    feature_count: usize,
    is_extruded: bool,
}

impl LayerBuilder {
    fn new(name: String, crs: Crs) -> Result<Self, AssetFailure> {
        Ok(Self {
            name,
            route: LonLatRoute::new(crs)?,
            columns: HashMap::new(),
            features: Vec::new(),
            feature_count: 0,
            is_extruded: false,
        })
    }

    fn push(&mut self, mut feature: Feature) -> Result<(), AssetFailure> {
        self.feature_count += 1;
        let mut geometry = VectorGeometry::default();
        if let Some(source) = &feature.geometry {
            self.route.push(source, &mut geometry).map_err(|reason| {
                AssetFailure::UploadedData(format!(
                    "layer {}, feature {}: {reason}",
                    self.name, self.feature_count
                ))
            })?;
        }
        if geometry == VectorGeometry::default() {
            return Ok(());
        }
        self.is_extruded |= !geometry.polygons.is_empty()
            && feature
                .properties
                .get("height")
                .is_some_and(Value::is_number);

        let mut new_names: Vec<&String> = feature
            .properties
            .keys()
            .filter(|name| !self.columns.contains_key(*name))
            .collect();
        // a HashMap lists its keys in another order on every run
        new_names.sort();
        for name in new_names {
            self.columns.insert(name.clone(), self.columns.len());
        }
        let last_column = feature
            .properties
            .keys()
            .map(|name| self.columns[name] + 1)
            .max()
            .unwrap_or(0);
        let mut properties = vec![Value::Null; last_column];
        for (name, value) in feature.properties.drain() {
            properties[self.columns[&name]] = value;
        }
        self.features.push(VectorFeature {
            geometry,
            properties,
        });
        Ok(())
    }
}

fn file_bytes_held(path: &Path) -> Result<u64, AssetFailure> {
    match lowercase_extension(path).as_str() {
        "shp" => shapefile_bytes_held(path),
        "gdb" => geodatabase_bytes_held(path),
        "gpkg" => geopackage_bytes_held(path),
        "kml" | "kmz" => Ok(stored_bytes(path)? * BYTES_HELD_PER_KML_BYTE),
        _ => Ok(stored_bytes(path)? * BYTES_HELD_PER_GEOJSON_BYTE),
    }
}

pub(crate) fn bytes_held(files: &[PathBuf]) -> Result<u64, AssetFailure> {
    files.iter().map(|path| file_bytes_held(path)).sum()
}

// an unpacked kmz has its models and overlays beside its kml
fn readable_file(
    path: &Path,
    scratch_dir: &Path,
    base: Option<&TerrainSurface>,
) -> Result<PathBuf, AssetFailure> {
    std::fs::create_dir_all(scratch_dir)
        .map_err(|error| format!("could not create {}: {error}", scratch_dir.display()))?;
    match lowercase_extension(path).as_str() {
        extension @ ("kml" | "kmz") => {
            let kml = if extension == "kmz" {
                unpacked_kml(path, &scratch_dir.join("unpacked"))?
            } else {
                path.to_path_buf()
            };
            match base {
                Some(base) => kml_on_terrain(&kml, base, &scratch_dir.join("on-terrain")),
                None => Ok(kml),
            }
        }
        "topojson" => {
            let decoded = scratch_dir.join(format!("{}.geojson", layer_name(path)));
            crate::topojson::write_geojson(path, &decoded)?;
            Ok(decoded)
        }
        _ => Ok(path.to_path_buf()),
    }
}

pub(crate) fn tile(
    files: &[PathBuf],
    output_dir: &Path,
    placement: &ModelPlacement,
    terrain: &TerrainAccess,
    external_tiler_jar: Option<&Path>,
    memory_bytes: u64,
    progress: &TilingProgress<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let upload_crs = upload_crs(placement.crs.as_deref())?;
    let scratch_dir = output_dir.join(READABLE_FILES_DIR);
    let base = placement
        .source_options
        .base_terrain
        .as_ref()
        .map(|base| TerrainSurface::open(base, terrain))
        .transpose()?;
    let mut readable_files = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        readable_files.push(readable_file(
            file,
            &scratch_dir.join(index.to_string()),
            base.as_ref(),
        )?);
    }
    let what = match files.len() {
        1 => "the vector file".to_string(),
        count => format!("the {count} vector files together"),
    };
    check_held_bytes(bytes_held(&readable_files)?, memory_bytes, &what)?;

    let mut source = SourceLayers::new(memory_bytes);
    let reading = progress.part(0.0..0.5).steps(files.len());
    for (file, readable) in files.iter().zip(&readable_files) {
        let extension = lowercase_extension(readable);
        source.extrudes_polygons = matches!(extension.as_str(), "geojson" | "json" | "gpkg");
        let read = match extension.as_str() {
            "shp" => read_shapefile_layer(readable, upload_crs.as_ref(), &mut source),
            "gdb" => read_geodatabase(readable, upload_crs.as_ref(), &mut source),
            "gpkg" => read_geopackage_layers(readable, upload_crs.as_ref(), &mut source),
            "kml" => read_kml_layers(readable, &mut source),
            _ => read_geojson_layer(readable, upload_crs.as_ref(), &mut source),
        };
        read.map_err(|failure| failure.prefixed(file.file_name().unwrap_or_default().display()))?;
        reading.finish(1)?;
    }

    let tiled = if source.needs_external_tiler {
        drop(source);
        TiledAsset {
            tiles_written: tile_vector_files(
                &readable_files,
                output_dir,
                placement,
                external_tiler_jar,
                memory_bytes,
                &progress.part(0.5..1.0),
            )?,
            dropped_elements: None,
            source_points: Vec::new(),
        }
    } else {
        let tiles = tile_vector_layers(&source.layers, output_dir, &progress.part(0.5..1.0))?;
        TiledAsset {
            tiles_written: tiles as u64,
            dropped_elements: (!source.notes.is_empty()).then(|| source.notes.join(". ")),
            source_points: Vec::new(),
        }
    };
    std::fs::remove_dir_all(&scratch_dir)
        .map_err(|error| format!("could not remove {}: {error}", scratch_dir.display()))?;
    Ok(tiled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geojson(features: &str) -> SourceLayers {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("places.geojson");
        std::fs::write(
            &path,
            format!(r#"{{"type":"FeatureCollection","features":[{features}]}}"#),
        )
        .unwrap();
        let mut source = SourceLayers::new(u64::MAX);
        read_geojson_layer(&path, None, &mut source).unwrap();
        source
    }

    #[test]
    fn features_with_different_properties_share_columns_and_one_without_geometry_is_noted() {
        let source = geojson(
            r#"{"type":"Feature","id":"first","properties":{"name":"a","kind":1},"geometry":{"type":"Point","coordinates":[7,47]}},
            {"type":"Feature","properties":{"name":"gone"},"geometry":null},
            {"type":"Feature","properties":{"area":2.5,"name":"b"},"geometry":{"type":"Point","coordinates":[8,48]}}"#,
        );

        let layer = &source.layers[0];
        assert_eq!(layer.property_names, ["id", "kind", "name", "area"]);
        let rows: Vec<&Vec<Value>> = layer
            .features
            .iter()
            .map(|feature| &feature.properties)
            .collect();
        assert_eq!(
            rows,
            [
                &vec![
                    Value::from("first"),
                    Value::from(1),
                    Value::from("a"),
                    Value::Null
                ],
                &vec![Value::Null, Value::Null, Value::from("b"), Value::from(2.5)],
            ]
        );
        assert_eq!(
            source.notes,
            ["1 of the 3 features of layer places have no geometry"]
        );
    }

    #[test]
    fn a_position_off_the_globe_is_refused_naming_its_feature() {
        let mut layer = LayerBuilder::new("roads".to_string(), Crs::wgs84()).unwrap();
        let feature = Feature {
            id: None,
            geometry: Some(FeatureGeometry::Point(topoi_core::Point(Coord::new(
                500_000.0,
                5_200_000.0,
            )))),
            properties: Default::default(),
        };

        let error = layer.push(feature).unwrap_err().to_string();

        assert!(error.contains("layer roads, feature 1"), "{error}");
        assert!(error.contains("off the globe"), "{error}");
    }

    #[test]
    fn a_shapefile_past_the_memory_of_a_job_is_refused_from_its_dbf_header() {
        let dir = tempfile::tempdir().unwrap();
        let shp = dir.path().join("parcels.shp");
        std::fs::write(&shp, b"").unwrap();
        let mut dbf_header = [0u8; 32];
        dbf_header[4..8].copy_from_slice(&2_000_000u32.to_le_bytes());
        dbf_header[8..10].copy_from_slice(&(32 * 11 + 1u16).to_le_bytes());
        std::fs::write(shp.with_extension("dbf"), dbf_header).unwrap();

        let placement = ModelPlacement::default();
        let progress = TilingProgress::unreported();
        let terrain = TerrainAccess {
            base_tiling: None,
            global_ground: None,
        };
        let error = tile(
            &[shp],
            dir.path(),
            &placement,
            &terrain,
            None,
            1 << 28,
            &progress,
        )
        .err()
        .unwrap()
        .to_string();

        assert!(error.contains("past the 268435456"), "{error}");
    }

    #[tokio::test]
    async fn an_endless_view_in_a_geopackage_is_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("endless.gpkg");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let mut connection = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        for statement in [
            "CREATE TABLE roads (id INTEGER, geom BLOB)",
            "INSERT INTO roads (id) VALUES (1), (2)",
            "CREATE VIEW endless AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT i FROM n",
        ] {
            sqlx::query(statement)
                .execute(&mut connection)
                .await
                .unwrap();
        }
        connection.close().await.unwrap();

        let roads = geopackage_attribute_count(&path, "roads").await.unwrap();
        let endless = geopackage_attribute_count(&path, "endless").await.unwrap();

        assert_eq!((roads, endless), (Some(4), None));
    }
}
