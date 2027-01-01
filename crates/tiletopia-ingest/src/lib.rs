pub mod acis;
pub mod citygml_reader;
pub mod cityjson_reader;
pub mod crs_detect;
pub mod dae_reader;
pub mod dem_wgs84;
pub mod dted_reader;
pub mod dxf_reader;
pub mod e57_reader;
pub mod fbx_reader;
pub mod gltf_reader;
pub mod hgt_reader;
pub mod ifc_edit;
pub mod ifc_elements;
mod ifc_openings;
pub mod ifc_property_write;
pub mod ifc_reader;
pub mod ifc_split;
pub mod ifc_stations;
pub mod landxml_reader;
pub mod las_reader;
pub mod mesh_section;
pub mod mesh_snap;
pub mod obj_reader;
pub mod ply_reader;
mod splat_compressed_ply_reader;
mod splat_georeference;
mod splat_ply_reader;
pub mod splat_reader;
mod splat_spz_reader;
pub mod texture_image;
pub mod tiff_reader;
pub mod usgs_dem_reader;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tiletopia_core::crs::{
    Coord3D, CrsDef, HeightsAbove, PointCloudRoute, ReprojError, SourcePoint, Transformer,
};
use tiletopia_core::height_axis::HeightAxis;
use tiletopia_core::mesh_tiler::DrawingProperties;
use tiletopia_core::point_cloud_tiler::{LocatedPointCloud, PointCloud};
use tiletopia_core::tiling_progress::{TilingProgress, TilingStopped};

// MeshData and the tiler's material group each have 24 + 12 + 8 bytes of position, normal and texcoord a vertex, and the tiler holds 12 more for simplification and 4 for colour
// TODO: measure peak bytes per vertex on a large public model before changing this or JOB_BUDGET_BYTES
const BYTES_HELD_PER_VERTEX: u64 = 104;
const BYTES_HELD_PER_MESH: u64 =
    std::mem::size_of::<MeshData>() as u64 + tiletopia_core::mesh_tiler::TILER_BYTES_PER_MESH;

/// Ingest errors.
#[derive(Debug, Error)]
pub enum IngestError {
    #[error("unsupported format: {0}")]
    UnsupportedFormat(String),
    #[error("parse error: {0}")]
    ParseError(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("reprojection error: {0}")]
    Reprojection(#[from] tiletopia_core::crs::ReprojError),
    #[error("{0}")]
    DemRefused(String),
    #[error("{0}")]
    PointCloudRefused(String),
    #[error("{0}")]
    SplatRefused(String),
    #[error("{0}")]
    ElementRefused(String),
    #[error("{0}")]
    TooLarge(String),
}

impl From<TilingStopped> for IngestError {
    fn from(stopped: TilingStopped) -> Self {
        Self::Io(stopped.into())
    }
}

/// A 3D point with optional colour and classification.
#[derive(Debug, Clone, Copy)]
pub struct Point3D {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub classification: u8,
    pub intensity: u16,
}

impl Point3D {
    pub fn push_to(self, cloud: &mut PointCloud) {
        cloud.push(
            [self.x, self.y, self.z],
            [self.r, self.g, self.b],
            self.classification,
            self.intensity,
        );
    }
}

/// Source data type.
#[derive(Debug, Clone)]
pub enum SourceData {
    PointCloud(Vec<Point3D>),
    Heightmap(Heightmap),
    Mesh(MeshData),
}

/// A 2D grid of elevation values.
#[derive(Debug, Clone)]
pub struct Heightmap {
    pub width: usize,
    pub height: usize,
    /// Row-major elevation values in meters.
    pub elevations: Vec<f64>,
    /// Geographic bounds [west, south, east, north] in degrees.
    pub bounds: [f64; 4],
    /// No-data value.
    pub nodata: Option<f64>,
}

impl Heightmap {
    pub fn elevation_at(&self, x: f64, y: f64) -> Option<f64> {
        let [west, south, east, north] = self.bounds;
        let last_column = (self.width - 1) as f64;
        let last_row = (self.height - 1) as f64;
        // tiff_reader::read bounds run to the pixel edges, dem_wgs84 moves them onto the outer samples
        let column = (x - west) / (east - west) * last_column;
        let row = (north - y) / (north - south) * last_row;
        if !(0.0..=last_column).contains(&column) || !(0.0..=last_row).contains(&row) {
            return None;
        }

        let (left, top) = (column as usize, row as usize);
        let right = (left + 1).min(self.width - 1);
        let bottom = (top + 1).min(self.height - 1);
        let (east_weight, south_weight) = (column - left as f64, row - top as f64);
        let at = |row: usize, column: usize| self.elevations[row * self.width + column];

        // nan times a zero weight is still nan
        let weighted = |value: f64, weight: f64| if weight == 0.0 { 0.0 } else { value * weight };
        let top_edge =
            weighted(at(top, left), 1.0 - east_weight) + weighted(at(top, right), east_weight);
        let bottom_edge = weighted(at(bottom, left), 1.0 - east_weight)
            + weighted(at(bottom, right), east_weight);
        let elevation =
            weighted(top_edge, 1.0 - south_weight) + weighted(bottom_edge, south_weight);
        elevation.is_finite().then_some(elevation)
    }
}

/// Mesh data from glTF/OBJ/etc.
///
/// One material per mesh: a source mesh painted with several materials is read
/// as several `MeshData`, which is what the GLB writer takes.
#[derive(Debug, Clone)]
pub struct MeshData {
    pub positions: Vec<[f64; 3]>,
    pub normals: Vec<[f32; 3]>,
    /// glTF UV space, origin at the top left. Empty, or one per position.
    pub texcoords: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    pub name: String,
    pub material: Option<Material>,
    /// The source element's stable identity, carried into the tiles as the
    /// `asset_id` feature property. IFC fills it with the element's GlobalId.
    pub asset_id: Option<String>,
    pub class: Option<String>,
    pub storey: Option<String>,
    pub element_color: Option<[u8; 4]>,
    pub drawing: Option<Box<DrawingProperties>>,
    pub double_sided: bool,
}

/// The single material a `MeshData` is painted with.
#[derive(Debug, Clone)]
pub struct Material {
    /// glTF `baseColorFactor`, RGBA.
    pub base_color_factor: [f32; 4],
    pub texture: Option<Texture>,
}

/// A texture image in its file encoding, with the dimensions it decodes to.
#[derive(Debug, Clone)]
pub struct Texture {
    pub image_data: Vec<u8>,
    /// `image/png` or `image/jpeg`, the two glTF takes.
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
}

impl From<MeshData> for tiletopia_core::mesh_tiler::MeshData {
    fn from(mesh: MeshData) -> Self {
        let (base_color_factor, texture) = match mesh.material {
            Some(material) => (Some(material.base_color_factor), material.texture),
            None => (None, None),
        };
        Self {
            positions: mesh.positions,
            normals: mesh.normals,
            texcoords: mesh.texcoords,
            indices: mesh.indices,
            name: mesh.name,
            asset_id: mesh.asset_id,
            class: mesh.class,
            storey: mesh.storey,
            element_color: mesh.element_color,
            drawing: mesh.drawing,
            double_sided: mesh.double_sided,
            base_color_factor,
            texture: texture.map(|texture| tiletopia_core::glb_writer::TextureData {
                image_data: texture.image_data,
                mime_type: texture.mime_type,
                width: texture.width,
                height: texture.height,
            }),
        }
    }
}

pub(crate) fn lowercase_extension(path: &std::path::Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// Read a point cloud file (LAS/LAZ).
pub fn read_point_cloud(path: &std::path::Path) -> Result<Vec<Point3D>, IngestError> {
    match lowercase_extension(path).as_deref() {
        Some("las" | "laz") => las_reader::read(path),
        Some("e57") => e57_reader::read(path),
        Some("ply") => ply_reader::read(path),
        Some(ext) => Err(IngestError::UnsupportedFormat(ext.to_string())),
        None => Err(IngestError::UnsupportedFormat("unknown".to_string())),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UploadCrs {
    pub system: crs_detect::DetectedCrs,
    pub overrides_the_files: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HeightReference {
    MeanSeaLevel,
    Wgs84,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UploadReference {
    pub crs: Option<UploadCrs>,
    pub heights: Option<HeightReference>,
}

pub struct PointsForExport {
    pub points: Vec<Point3D>,
    pub is_wgs84: bool,
}

struct PointBudget {
    max_bytes_held: u64,
    bytes_per_point: u64,
    job: &'static str,
    advice: &'static str,
}

fn stored_point_count(path: &std::path::Path) -> Result<u64, IngestError> {
    // the las, e57 and ply readers stop at the count in the header, however many points follow
    match lowercase_extension(path).as_deref() {
        Some("las" | "laz") => Ok(las_reader::open(path)?.header().number_of_points()),
        Some("e57") => e57_reader::point_count(path),
        Some("ply") => Ok(ply_reader::point_count(path)?),
        other => Err(IngestError::UnsupportedFormat(
            other.unwrap_or("unknown").to_string(),
        )),
    }
}

fn point_count_within(path: &std::path::Path, budget: PointBudget) -> Result<u64, IngestError> {
    let point_count = stored_point_count(path)?;
    let most_points = budget.max_bytes_held / budget.bytes_per_point;
    if point_count > most_points {
        let file_name = path.file_name().unwrap_or_default().display();
        return Err(IngestError::PointCloudRefused(format!(
            "{file_name} has {point_count} points, and {} on this server takes at most {most_points} \
             from this format. {}",
            budget.job, budget.advice
        )));
    }
    Ok(point_count)
}

pub fn check_export_point_count(
    path: &std::path::Path,
    max_bytes_held: u64,
) -> Result<u64, IngestError> {
    point_count_within(
        path,
        PointBudget {
            max_bytes_held,
            bytes_per_point: std::mem::size_of::<Point3D>() as u64,
            job: "an export",
            advice: "Thin or split the file, and upload and export the result",
        },
    )
}

/// Read a point cloud file and reproject to WGS84 if needed.
pub fn read_point_cloud_wgs84(
    path: &std::path::Path,
    upload: &UploadReference,
    max_bytes_held: u64,
) -> Result<PointsForExport, IngestError> {
    check_export_point_count(path, max_bytes_held)?;
    let mut points = read_point_cloud(path)?;
    let system = ScanSystem::of(path, upload)?;
    let to_wgs84 = system
        .route_to(CrsDef::Epsg(crs_detect::WGS84_GEOGRAPHIC_3D_EPSG))
        .transpose()?;
    if let Some(to_wgs84) = &to_wgs84 {
        for point in &mut points {
            [point.x, point.y, point.z] = to_wgs84.apply([point.x, point.y, point.z])?;
        }
    }
    Ok(PointsForExport {
        points,
        is_wgs84: to_wgs84.is_some(),
    })
}

// tiling a laz of 10.6 million points took 270 MB, 20 bytes of each point in CloudPoint
const BYTES_HELD_PER_TILED_POINT: u64 = 26;
// the e57 and ply readers return every point as a Point3D before the first one is copied for tiling
const BYTES_HELD_PER_READ_AND_TILED_POINT: u64 =
    BYTES_HELD_PER_TILED_POINT + std::mem::size_of::<Point3D>() as u64;

fn is_las(path: &std::path::Path) -> bool {
    matches!(lowercase_extension(path).as_deref(), Some("las" | "laz"))
}

fn bytes_per_tiled_point_while_reading(path: &std::path::Path) -> u64 {
    if is_las(path) {
        BYTES_HELD_PER_TILED_POINT
    } else {
        BYTES_HELD_PER_READ_AND_TILED_POINT
    }
}

pub fn bytes_held_by_point_cloud_tiling(paths: &[std::path::PathBuf]) -> Result<u64, IngestError> {
    let mut points_before = 0u64;
    let mut most_bytes = 0;
    for path in paths {
        let points = stored_point_count(path)?;
        let bytes = u64::saturating_mul(points_before, BYTES_HELD_PER_TILED_POINT)
            .saturating_add(points.saturating_mul(bytes_per_tiled_point_while_reading(path)));
        most_bytes = most_bytes.max(bytes);
        points_before = points_before.saturating_add(points);
    }
    Ok(most_bytes)
}

pub fn read_located_point_cloud(
    path: &std::path::Path,
    fallback_source_epsg: Option<u32>,
    max_bytes_held: u64,
) -> Result<LocatedPointCloud, IngestError> {
    let upload = UploadReference {
        crs: fallback_source_epsg.map(|code| UploadCrs {
            system: CrsDef::Epsg(code).into(),
            overrides_the_files: false,
        }),
        heights: None,
    };
    read_merged_point_cloud(
        &[path.to_path_buf()],
        &upload,
        max_bytes_held,
        &TilingProgress::unreported(),
    )
}

const POINTS_PER_PROGRESS_REPORT: usize = 65_536;

pub fn read_merged_point_cloud(
    paths: &[std::path::PathBuf],
    upload: &UploadReference,
    max_bytes_held: u64,
    progress: &TilingProgress<'_>,
) -> Result<LocatedPointCloud, IngestError> {
    let mut point_count = 0u64;
    for path in paths {
        let bytes_before = point_count.saturating_mul(BYTES_HELD_PER_TILED_POINT);
        point_count += point_count_within(
            path,
            PointBudget {
                max_bytes_held: max_bytes_held.saturating_sub(bytes_before),
                bytes_per_point: bytes_per_tiled_point_while_reading(path),
                job: match point_count {
                    0 => "a tiling job",
                    _ => "a tiling job that merges it with the files before it",
                },
                advice: "Thin or split the file, or tile it with the tiletopia command, which has no limit",
            },
        )?;
    }

    let systems: Vec<ScanSystem> = paths
        .iter()
        .map(|path| ScanSystem::of(path, upload))
        .collect::<Result<_, IngestError>>()?;
    let routes = paths
        .iter()
        .zip(&systems)
        .map(|(path, system)| system.route_to_ecef(path))
        .collect::<Result<Vec<PointCloudRoute>, IngestError>>()?;
    let share_a_system = systems.windows(2).all(|pair| pair[0] == pair[1]);

    let mut cloud = PointCloud::default();
    cloud
        .try_reserve_exact(point_count as usize)
        .map_err(|error| IngestError::ParseError(format!("{point_count} points: {error}")))?;
    let read_points = progress.steps(point_count.max(1) as usize);
    let mut source_points: Vec<SourcePoint> = Vec::new();
    for ((path, route), system) in paths.iter().zip(&routes).zip(&systems) {
        let mut is_first_point = true;
        let mut points_in_file = 0;
        let mut keep = |mut point: Point3D| -> Result<(), IngestError> {
            if std::mem::take(&mut is_first_point)
                && let Some(source_point) = system.source_point([point.x, point.y, point.z])?
                && source_points
                    .iter()
                    .all(|known| known.crs != source_point.crs)
            {
                source_points.push(source_point);
            }
            if !share_a_system {
                [point.x, point.y, point.z] = route.apply([point.x, point.y, point.z])?;
            }
            point.push_to(&mut cloud);
            points_in_file += 1;
            if points_in_file % POINTS_PER_PROGRESS_REPORT == 0 {
                read_points.finish(POINTS_PER_PROGRESS_REPORT)?;
            }
            Ok(())
        };
        if is_las(path) {
            for point in las_reader::points(&mut las_reader::open(path)?)? {
                keep(point?)?;
            }
        } else {
            for point in read_point_cloud(path)? {
                keep(point)?;
            }
        }
    }
    let to_earth = if share_a_system {
        routes
            .into_iter()
            .next()
            .ok_or_else(|| IngestError::ParseError("no point cloud file to read".to_string()))?
    } else {
        crs_detect::point_cloud_route_to_ecef(CrsDef::Epsg(
            crs_detect::EARTH_CENTERED_EARTH_FIXED_EPSG,
        ))?
    };
    Ok(LocatedPointCloud {
        cloud,
        to_earth,
        source_points,
    })
}

pub fn point_cloud_crs(
    path: &std::path::Path,
    upload_crs: Option<&UploadCrs>,
) -> crs_detect::DetectedCrs {
    let Some(upload_crs) = upload_crs else {
        return crs_detect::detect_crs(path);
    };
    if upload_crs.overrides_the_files {
        return upload_crs.system.clone();
    }
    let in_file = crs_detect::detect_crs(path);
    let Some(route) = crs_detect::route_to_ecef(&in_file) else {
        return upload_crs.system.clone();
    };
    if let Err(error) = route {
        tracing::warn!(
            "{}: the upload's CRS is used, the file's failed: {error}",
            path.display()
        );
        return upload_crs.system.clone();
    }
    in_file
}

#[derive(Debug, Clone, PartialEq)]
enum ScanHeights {
    OfTheSystem,
    Above {
        reference: HeightsAbove,
        metres_per_unit: f64,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct ScanSystem {
    crs: crs_detect::DetectedCrs,
    heights: ScanHeights,
}

impl ScanSystem {
    fn of(path: &std::path::Path, upload: &UploadReference) -> Result<Self, IngestError> {
        let crs = point_cloud_crs(path, upload.crs.as_ref());
        let with_its_heights = |crs| Self {
            crs,
            heights: ScanHeights::OfTheSystem,
        };
        let Some(definition) = crs.definition() else {
            return Ok(with_its_heights(crs));
        };
        let in_system = HeightAxis::of(&definition)?;
        if definition.is_geocentric()? || (in_system.is_some() && upload.heights.is_none()) {
            return Ok(with_its_heights(crs));
        }
        let cannot_read_heights = |error: ReprojError| {
            IngestError::PointCloudRefused(format!(
                "the heights of {} cannot be converted: {error}",
                path.display()
            ))
        };
        let named = match in_system {
            Some(axis) => Some(axis),
            None if is_las(path) => {
                crs_detect::height_axis_of_las_keys(path).map_err(|error| match error {
                    IngestError::Reprojection(error) => cannot_read_heights(error),
                    other => other,
                })?
            }
            None => None,
        };
        let coordinate_unit = definition.axis_units()?.metres_per_projected_unit;
        let metres_per_unit = named
            .as_ref()
            .map(|axis| axis.metres_per_unit)
            .or(coordinate_unit)
            .unwrap_or(1.0);
        let reference = match (upload.heights, named.filter(|axis| axis.names_a_datum)) {
            (Some(HeightReference::Wgs84), _) => HeightsAbove::Ellipsoid,
            (Some(HeightReference::MeanSeaLevel), _) => HeightsAbove::SeaLevel,
            (None, Some(axis)) if axis.is_above_ellipsoid() => HeightsAbove::Ellipsoid,
            (None, Some(axis)) => {
                let compound = axis.crs_with(&definition).map_err(cannot_read_heights)?;
                return Ok(with_its_heights(crs_detect::DetectedCrs::WellKnownText(
                    compound,
                )));
            }
            // surveys in map coordinates give heights above sea level, and GNSS gives longitude and latitude with ellipsoidal ones
            (None, None) if coordinate_unit.is_some() => HeightsAbove::SeaLevel,
            (None, None) => HeightsAbove::Ellipsoid,
        };
        Ok(Self {
            crs: definition.horizontal()?.into(),
            heights: ScanHeights::Above {
                reference,
                metres_per_unit,
            },
        })
    }

    fn route_to(&self, target: CrsDef) -> Option<Result<PointCloudRoute, ReprojError>> {
        let source = self.crs.definition()?;
        Some(match self.heights {
            ScanHeights::OfTheSystem => PointCloudRoute::new(source, target),
            ScanHeights::Above {
                reference,
                metres_per_unit,
            } => PointCloudRoute::with_heights_above(reference, metres_per_unit, source, target),
        })
    }

    fn route_to_ecef(&self, path: &std::path::Path) -> Result<PointCloudRoute, IngestError> {
        if let crs_detect::DetectedCrs::EastNorthUp(origin) = &self.crs {
            return Ok(PointCloudRoute::from_east_north_up(origin));
        }
        let route = self
            .route_to(CrsDef::Epsg(crs_detect::EARTH_CENTERED_EARTH_FIXED_EPSG))
            .ok_or_else(|| {
                IngestError::PointCloudRefused(format!(
                    "{} names no coordinate reference system, so its place on the earth is unknown: \
                     upload it with crs, or run tiletopia tile with --crs, such as EPSG:32632",
                    path.display()
                ))
            })?;
        Ok(route?)
    }

    fn source_point(&self, position: [f64; 3]) -> Result<Option<SourcePoint>, IngestError> {
        let Some(definition) = self.crs.definition() else {
            return Ok(None);
        };
        let [x, y, z] = position;
        let position = Coord3D { x, y, z };
        let is_above_sea_level = matches!(
            self.heights,
            ScanHeights::Above {
                reference: HeightsAbove::SeaLevel,
                ..
            }
        );
        if !is_above_sea_level {
            return Ok(Some(SourcePoint {
                crs: definition,
                position,
            }));
        }
        let to_wgs84 = Transformer::new(
            definition,
            CrsDef::Epsg(crs_detect::WGS84_GEOGRAPHIC_3D_EPSG),
        );
        Ok(Some(SourcePoint {
            crs: CrsDef::wgs84_above_sea_level(),
            position: to_wgs84.transform(position)?,
        }))
    }
}

/// Read a heightmap from a GeoTIFF, DTED, or HGT file.
pub fn read_heightmap(path: &std::path::Path) -> Result<Heightmap, IngestError> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase);
    match extension.as_deref() {
        Some("tif" | "tiff") => tiff_reader::read(path),
        Some("dt0" | "dt1" | "dt2") => dted_reader::read(path),
        Some("hgt") => hgt_reader::read(path),
        Some("dem") => usgs_dem_reader::read(path),
        Some(ext) => Err(IngestError::UnsupportedFormat(ext.to_string())),
        None => Err(IngestError::UnsupportedFormat("unknown".to_string())),
    }
}

pub fn read_mesh(
    path: &std::path::Path,
    max_bytes_held: u64,
) -> Result<Vec<MeshData>, IngestError> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("gltf" | "glb") => gltf_reader::read(path),
        Some("obj") => obj_reader::read(path),
        Some("fbx") => fbx_reader::read(path),
        Some("dae") => dae_reader::read(path, max_bytes_held),
        Some("ifc") => ifc_reader::read(path, max_bytes_held),
        Some("gml" | "xml") => citygml_reader::read(path, max_bytes_held),
        Some("json") => {
            // Check if it's CityJSON by peeking at the content
            let data = std::fs::read_to_string(path)?;
            if data.contains("\"CityJSON\"") {
                // Re-read via the CityJSON reader (it re-reads the file, but keeps the API clean)
                cityjson_reader::read(path)
            } else {
                Err(IngestError::UnsupportedFormat(
                    "json (not CityJSON)".to_string(),
                ))
            }
        }
        Some(ext) => Err(IngestError::UnsupportedFormat(ext.to_string())),
        None => Err(IngestError::UnsupportedFormat("unknown".to_string())),
    }
}
