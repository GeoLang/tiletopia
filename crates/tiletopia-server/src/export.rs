//! Export system — package processed data for download.
//!
//! Supports exporting:
//! - 3D Tiles packages (zip)
//! - Point clouds (LAS/LAZ)
//! - Terrain tiles (quantized mesh bundle)
//! - Offline viewer bundles (zip: the tileset plus a CesiumJS page)

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::{RwLock, Semaphore};
use uuid::Uuid;

use tiletopia_ingest::{IngestError, PointsForExport, UploadReference};

use crate::asset_files::{files_below, zip_files};
use crate::db::Database;
use crate::elevation::BUILD_BUDGET_BYTES;
use crate::ion_upload::remove_dir_if_present;
use crate::job_queue::{MERGED_FILES_LIST, main_files};
use crate::offline_export::tileset_files;
use crate::terrain_bundle::LAYER_JSON;
use crate::tiling_output::TILESET_FILE;
use crate::tilings::{LiveTiling, live_tiling, refuse_replaced_tiling};
use crate::user_storage::{StorageClaim, bytes_below};

/// Export format options.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ExportFormat {
    /// 3D Tiles package (.zip)
    Tiles3DZip,
    /// Point cloud (LAS 1.2)
    Las,
    /// Point cloud (compressed LAZ)
    Laz,
    /// Terrain tiles bundle
    TerrainBundle,
    /// OBJ mesh
    Obj,
    /// The tileset plus a CesiumJS viewer page (.zip)
    OfflineViewer,
}

/// One offered format, keyed by the id clients send.
pub struct FormatInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub extension: &'static str,
    pub format: ExportFormat,
}

/// The formats the API offers. The formats endpoint renders this and the create
/// endpoint parses ids against it, so the advertised set cannot drift from the
/// accepted set.
pub const EXPORT_FORMATS: &[FormatInfo] = &[
    FormatInfo {
        id: "3dtiles_zip",
        name: "3D Tiles (ZIP)",
        extension: ".zip",
        format: ExportFormat::Tiles3DZip,
    },
    FormatInfo {
        id: "las",
        name: "LAS 1.2",
        extension: ".las",
        format: ExportFormat::Las,
    },
    FormatInfo {
        id: "laz",
        name: "LAZ (compressed)",
        extension: ".laz",
        format: ExportFormat::Laz,
    },
    FormatInfo {
        id: "terrain_bundle",
        name: "Terrain Bundle",
        extension: ".zip",
        format: ExportFormat::TerrainBundle,
    },
    FormatInfo {
        id: "obj",
        name: "OBJ Mesh",
        extension: ".obj",
        format: ExportFormat::Obj,
    },
    FormatInfo {
        id: "offline_viewer",
        name: "Offline Viewer Bundle",
        extension: ".zip",
        format: ExportFormat::OfflineViewer,
    },
];

/// A CesiumJS `Build/Cesium` directory to copy into every offline viewer
/// bundle, which the Docker image sets. Unset, the exported page loads CesiumJS
/// from cesium.com instead and says on screen that it needs the network.
const CESIUM_BUILD_DIR_VAR: &str = "TILETOPIA_CESIUM_DIR";

/// How long a finished export stays downloadable. Past it the job reads
/// `Expired`, the download answers 410, and the scheduled sweep takes the files.
pub const EXPORT_LIFETIME_DAYS: i64 = 7;

impl ExportFormat {
    /// Resolve one of the ids advertised by [`EXPORT_FORMATS`].
    pub fn from_id(id: &str) -> Option<Self> {
        EXPORT_FORMATS
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.format.clone())
    }
}

/// Export job status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ExportStatus {
    Queued,
    Processing,
    Ready,
    Expired,
    Failed(String),
}

/// An export job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportJob {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub asset_id: Uuid,
    pub format: ExportFormat,
    pub status: ExportStatus,
    pub progress_percent: u8,
    pub file_size_bytes: Option<u64>,
    pub download_url: Option<String>,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub created_at: Timestamp,
    #[serde(serialize_with = "crate::rfc3339::serialize_optional")]
    pub completed_at: Option<Timestamp>,
    #[serde(serialize_with = "crate::rfc3339::serialize_optional")]
    pub expires_at: Option<Timestamp>,
    #[serde(skip)]
    pub upload: UploadReference,
}

/// Export engine.
pub struct ExportEngine {
    jobs: Arc<RwLock<Vec<ExportJob>>>,
    pub export_slots: Semaphore,
    claims: Mutex<HashMap<Uuid, Arc<StorageClaim>>>,
}

impl Default for ExportEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ExportEngine {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(RwLock::new(Vec::new())),
            export_slots: Semaphore::new(1),
            claims: Mutex::default(),
        }
    }

    /// Create a new export job.
    pub async fn create_export(
        &self,
        tenant_id: Uuid,
        asset_id: Uuid,
        format: ExportFormat,
        upload: UploadReference,
    ) -> ExportJob {
        let job = ExportJob {
            id: Uuid::new_v4(),
            tenant_id,
            asset_id,
            format,
            status: ExportStatus::Queued,
            progress_percent: 0,
            file_size_bytes: None,
            download_url: None,
            created_at: Timestamp::now(),
            completed_at: None,
            expires_at: Some(
                Timestamp::now() + SignedDuration::from_hours(EXPORT_LIFETIME_DAYS * 24),
            ),
            upload,
        };
        self.jobs.write().await.push(job.clone());
        job
    }

    /// Retire every ready job whose `expires_at` has passed. Both reads run this
    /// first, so a job that expired while the process sat idle never reads back
    /// as `Ready`.
    pub async fn expire_due(&self, now: Timestamp) {
        let mut jobs = self.jobs.write().await;
        for job in jobs.iter_mut() {
            if job.status != ExportStatus::Ready {
                continue;
            }
            if job.expires_at.is_some_and(|at| at <= now) {
                job.status = ExportStatus::Expired;
            }
        }
    }

    fn lock_claims(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Arc<StorageClaim>>> {
        self.claims.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) async fn remove_files(
        &self,
        data_dir: &std::path::Path,
        id: Uuid,
    ) -> Result<(), String> {
        remove_dir_if_present(&exports_dir(data_dir).join(id.to_string())).await?;
        self.lock_claims().remove(&id);
        Ok(())
    }

    pub(crate) async fn delete_export(
        &self,
        data_dir: &std::path::Path,
        id: Uuid,
    ) -> Result<(), String> {
        self.remove_files(data_dir, id).await?;
        self.jobs.write().await.retain(|job| job.id != id);
        Ok(())
    }

    /// Move a job's expiry. Nothing on a route path calls this: it is how a test
    /// reaches the expired paths without waiting a week.
    pub async fn set_expires_at(&self, id: Uuid, at: Timestamp) {
        let mut jobs = self.jobs.write().await;
        if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
            job.expires_at = Some(at);
        }
    }

    /// List export jobs for a tenant.
    pub async fn list_exports(&self, tenant_id: Option<Uuid>) -> Vec<ExportJob> {
        self.expire_due(Timestamp::now()).await;
        let jobs = self.jobs.read().await;
        match tenant_id {
            Some(id) => jobs.iter().filter(|j| j.tenant_id == id).cloned().collect(),
            None => jobs.clone(),
        }
    }

    /// Get export job by ID.
    pub async fn get_export(&self, id: Uuid) -> Option<ExportJob> {
        self.expire_due(Timestamp::now()).await;
        self.jobs.read().await.iter().find(|j| j.id == id).cloned()
    }

    /// Execute an export job — converts asset data to the requested format.
    pub async fn execute_export(
        &self,
        job_id: Uuid,
        db: &Database,
        data_dir: &std::path::Path,
        claim: Arc<StorageClaim>,
    ) -> Result<std::path::PathBuf, String> {
        // Mark as processing
        {
            let mut jobs = self.jobs.write().await;
            if let Some(job) = jobs.iter_mut().find(|j| j.id == job_id) {
                job.status = ExportStatus::Processing;
                job.progress_percent = 10;
            }
        }

        let job = self.get_export(job_id).await.ok_or("Job not found")?;

        let output_dir = exports_dir(data_dir).join(job_id.to_string());
        std::fs::create_dir_all(&output_dir)
            .map_err(|e| format!("Failed to create output dir: {e}"))?;

        let encoded = async {
            let path = Self::encode_live_tiles(&job, &output_dir, db, data_dir).await?;
            let bytes = bytes_below(&output_dir)
                .await
                .map_err(|error| error.to_string())?;
            claim
                .make_room(bytes)
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(path)
        };
        let output_path = match encoded.await {
            Ok(path) => path,
            Err(reason) => {
                if let Err(error) = remove_dir_if_present(&output_dir).await {
                    tracing::error!("export {job_id}: {error}");
                }
                let mut jobs = self.jobs.write().await;
                if let Some(j) = jobs.iter_mut().find(|j| j.id == job_id) {
                    j.status = ExportStatus::Failed(reason.clone());
                    j.completed_at = Some(Timestamp::now());
                }
                return Err(reason);
            }
        };

        let file_size = std::fs::metadata(&output_path)
            .map(|m| m.len())
            .unwrap_or(0);

        self.lock_claims().insert(job_id, claim);
        // Mark as ready
        {
            let mut jobs = self.jobs.write().await;
            if let Some(job) = jobs.iter_mut().find(|j| j.id == job_id) {
                job.status = ExportStatus::Ready;
                job.progress_percent = 100;
                job.file_size_bytes = Some(file_size);
                job.completed_at = Some(Timestamp::now());
                job.download_url = Some(format!("/api/v1/exports/download/{job_id}"));
            }
        }

        Ok(output_path)
    }

    async fn encode_live_tiles(
        job: &ExportJob,
        output_dir: &std::path::Path,
        db: &Database,
        data_dir: &std::path::Path,
    ) -> Result<std::path::PathBuf, String> {
        let tiling = match job.format {
            ExportFormat::Tiles3DZip
            | ExportFormat::OfflineViewer
            | ExportFormat::TerrainBundle => live_tiling(db, data_dir, job.asset_id)
                .await
                .map_err(|error| {
                    format!(
                        "reading the tiling of asset {} failed: {error}",
                        job.asset_id
                    )
                })?,
            _ => None,
        };
        let encoded = Self::encode(job, output_dir, data_dir, tiling.as_ref());
        refuse_replaced_tiling(db, tiling.as_ref()).await?;
        encoded
    }

    /// Encode the asset into the requested format, returning the output file path.
    ///
    /// points are read from the original upload at
    /// `data_dir/{asset_id}/input/{file}`, tiles and terrain from what the tiling
    /// job wrote.
    fn encode(
        job: &ExportJob,
        output_dir: &std::path::Path,
        data_dir: &std::path::Path,
        tiling: Option<&LiveTiling>,
    ) -> Result<std::path::PathBuf, String> {
        let path = match &job.format {
            ExportFormat::Obj => {
                let path = output_dir.join("export.obj");
                let points = read_asset_points(data_dir, job)?.points;
                write_obj(&path, job.asset_id, &points).map_err(|e| format!("Write error: {e}"))?;
                path
            }
            ExportFormat::Tiles3DZip => {
                let path = output_dir.join("tileset.zip");
                write_tileset_zip(&path, tileset_dir(tiling, job.asset_id)?)?;
                path
            }
            ExportFormat::Las | ExportFormat::Laz => {
                let compress = matches!(job.format, ExportFormat::Laz);
                let cloud = read_asset_points(data_dir, job)?;
                let path = output_dir.join(if compress { "export.laz" } else { "export.las" });
                write_las(&path, &cloud)?;
                path
            }
            ExportFormat::TerrainBundle => {
                let path = output_dir.join("terrain.zip");
                write_terrain_bundle(&path, tiling, job.asset_id)?;
                path
            }
            ExportFormat::OfflineViewer => {
                let path = output_dir.join("offline_viewer.zip");
                write_offline_viewer(&path, output_dir, tileset_dir(tiling, job.asset_id)?, job)?;
                path
            }
        };
        Ok(path)
    }
}

/// Where every finished export sits, one directory per job. Also what
/// [`crate::scheduler`] prunes.
pub fn exports_dir(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("exports")
}

/// Locate the encoded file a finished job wrote. `encode` names it per format,
/// and the job record does not keep the path, so the output dir is scanned.
pub fn exported_file(data_dir: &std::path::Path, job_id: Uuid) -> Option<std::path::PathBuf> {
    std::fs::read_dir(exports_dir(data_dir).join(job_id.to_string()))
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_file())
}

const POINT_CLOUD_EXTENSIONS: &[&str] = &["las", "laz", "e57", "ply"];

fn find_input_point_clouds(
    data_dir: &std::path::Path,
    asset_id: Uuid,
) -> Result<Vec<std::path::PathBuf>, IngestError> {
    let input_dir = data_dir.join(asset_id.to_string()).join("input");
    let merged = input_dir.join(MERGED_FILES_LIST);
    if merged.is_file() {
        return main_files(&merged);
    }
    let Ok(entries) = std::fs::read_dir(input_dir) else {
        return Ok(Vec::new());
    };
    Ok(entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            let extension = crate::upload::lowercase_extension(p);
            p.is_file() && POINT_CLOUD_EXTENSIONS.contains(&extension.as_str())
        })
        .into_iter()
        .collect())
}

pub fn check_point_cloud_size(
    data_dir: &std::path::Path,
    asset_id: Uuid,
    format: &ExportFormat,
) -> Result<(), IngestError> {
    if !matches!(
        format,
        ExportFormat::Las | ExportFormat::Laz | ExportFormat::Obj
    ) {
        return Ok(());
    }
    let mut bytes_left = BUILD_BUDGET_BYTES;
    for input in find_input_point_clouds(data_dir, asset_id)? {
        let points = tiletopia_ingest::check_export_point_count(&input, bytes_left)?;
        bytes_left -= points * std::mem::size_of::<tiletopia_ingest::Point3D>() as u64;
    }
    Ok(())
}

/// Read the asset's point cloud from its original upload, reprojected to WGS84.
fn read_asset_points(
    data_dir: &std::path::Path,
    job: &ExportJob,
) -> Result<PointsForExport, String> {
    let inputs = find_input_point_clouds(data_dir, job.asset_id)
        .map_err(|e| format!("failed to read the list of point clouds: {e}"))?;
    if inputs.is_empty() {
        return Err(format!(
            "no input point cloud on disk for asset {}",
            job.asset_id
        ));
    }
    let mut cloud = PointsForExport {
        points: Vec::new(),
        is_wgs84: true,
    };
    for input in &inputs {
        let bytes_held = std::mem::size_of_val(cloud.points.as_slice()) as u64;
        let read = tiletopia_ingest::read_point_cloud_wgs84(
            input,
            &job.upload,
            BUILD_BUDGET_BYTES - bytes_held,
        )
        .map_err(|e| format!("failed to read point cloud: {e}"))?;
        cloud.is_wgs84 &= read.is_wgs84;
        cloud.points.extend(read.points);
    }
    if cloud.points.is_empty() {
        return Err("point cloud has no points to export".to_string());
    }
    Ok(cloud)
}

fn write_obj(
    path: &std::path::Path,
    asset_id: Uuid,
    points: &[tiletopia_ingest::Point3D],
) -> std::io::Result<()> {
    use std::io::Write;
    let mut obj = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(
        obj,
        "# TileTopia OBJ Export\n# Asset: {asset_id}\n# Exported: {}\n# Points: {}\n\n",
        crate::rfc3339::format(Timestamp::now()),
        points.len()
    )?;
    for p in points {
        writeln!(obj, "v {} {} {}", p.x, p.y, p.z)?;
    }
    obj.flush()
}

fn write_las(path: &std::path::Path, cloud: &PointsForExport) -> Result<(), String> {
    let PointsForExport { points, is_wgs84 } = cloud;
    let has_color = points.iter().any(|p| [p.r, p.g, p.b] != [0; 3]);
    // derive scale/offset per axis from the data extent so coordinates fit the
    // i32 storage range without overflow (default transform has scale 0 = div by zero)
    let mut min = [f64::MAX; 3];
    let mut max = [f64::MIN; 3];
    for p in points {
        for (i, v) in [p.x, p.y, p.z].into_iter().enumerate() {
            min[i] = min[i].min(v);
            max[i] = max[i].max(v);
        }
    }
    let transform = |i: usize| las::Transform {
        scale: (max[i] - min[i]).max(1.0) / 2.0e9,
        offset: min[i],
    };

    let mut builder = las::Builder::new(Default::default()).map_err(|e| e.to_string())?;
    builder.version = las::Version::new(1, 2);
    builder.point_format =
        las::point::Format::new(if has_color { 2 } else { 0 }).map_err(|e| e.to_string())?;
    if *is_wgs84 {
        // GeoTIFF keys: model type geographic, raster type area, EPSG:4326, angles in degrees
        const GEO_KEYS: [u16; 20] = [
            1, 1, 0, 4, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326, 2054, 0, 1, 9102,
        ];
        builder.vlrs.push(las::Vlr {
            user_id: "LASF_Projection".to_string(),
            record_id: 34735,
            description: "GeoTIFF GeoKeyDirectoryTag".to_string(),
            data: GEO_KEYS
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        });
    }
    builder.transforms = las::Vector {
        x: transform(0),
        y: transform(1),
        z: transform(2),
    };
    builder.generating_software = "tiletopia".to_string();
    let header = builder.into_header().map_err(|e| e.to_string())?;

    // Writer::from_path compresses when the path ends in .laz (laz feature).
    let mut writer = las::Writer::from_path(path, header).map_err(|e| e.to_string())?;
    for p in points {
        writer
            .write_point(las::Point {
                x: p.x,
                y: p.y,
                z: p.z,
                intensity: p.intensity,
                classification: las::point::Classification::new(p.classification)
                    .unwrap_or(las::point::Classification::Unclassified),
                // 257 takes 255 to 65535, the full range of LAS's 16-bit channels
                color: has_color.then(|| {
                    las::Color::new(
                        u16::from(p.r) * 257,
                        u16::from(p.g) * 257,
                        u16::from(p.b) * 257,
                    )
                }),
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
    }
    writer.close().map_err(|e| e.to_string())
}

fn write_terrain_bundle(
    path: &std::path::Path,
    tiling: Option<&LiveTiling>,
    asset_id: Uuid,
) -> Result<(), String> {
    let bundle = tiling
        .filter(|tiling| tiling.directory.join(LAYER_JSON).is_file())
        .ok_or_else(|| {
            format!(
                "asset {asset_id} has no terrain to export: it has no DEM, or its DEM could not \
                 be tiled. GET /api/v1/assets/{asset_id}/jobs reports the tiling job"
            )
        })?;
    zip_tree(&bundle.directory, path)
}

fn tileset_dir(tiling: Option<&LiveTiling>, asset_id: Uuid) -> Result<&std::path::Path, String> {
    tiling
        .filter(|tiling| tiling.directory.join(TILESET_FILE).is_file())
        .map(|tiling| tiling.directory.as_path())
        .ok_or_else(|| {
            format!(
                "asset {asset_id} has no tiles to view or export: only a tiled point cloud, model \
                 or vector file has a 3D tileset"
            )
        })
}

fn write_tileset_zip(path: &std::path::Path, tileset_dir: &std::path::Path) -> Result<(), String> {
    let files = tileset_files(tileset_dir).map_err(|e| format!("Read error: {e}"))?;
    zip_files(&files, path, |_| Ok(()))
}

/// Zip an offline viewer bundle: the asset's tiles, a CesiumJS page over them,
/// and a script that serves the directory.
///
/// The bundle is staged in a directory beside the zip and removed again, because
/// [`exported_file`] hands the download the one file in the job's output
/// directory.
fn write_offline_viewer(
    path: &std::path::Path,
    output_dir: &std::path::Path,
    tileset_dir: &std::path::Path,
    job: &ExportJob,
) -> Result<(), String> {
    let config = crate::offline_export::OfflineExportConfig {
        title: format!("TileTopia asset {}", job.asset_id),
        cesium_build_dir: std::env::var_os(CESIUM_BUILD_DIR_VAR).map(std::path::PathBuf::from),
        ..Default::default()
    };

    let staging = output_dir.join("viewer");
    crate::offline_export::export_offline_viewer(tileset_dir, &staging, &config)
        .map_err(|e| format!("Write error: {e}"))?;
    zip_tree(&staging, path)?;
    std::fs::remove_dir_all(&staging).map_err(|e| format!("Write error: {e}"))?;
    Ok(())
}

fn zip_tree(dir: &std::path::Path, path: &std::path::Path) -> Result<(), String> {
    let files = files_below(dir).map_err(|e| format!("Read error: {e}"))?;
    zip_files(&files, path, |_| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tilings::seeded;
    use crate::user_storage::claim_in;

    #[tokio::test]
    async fn test_create_export() {
        let engine = ExportEngine::new();
        let job = engine
            .create_export(
                Uuid::new_v4(),
                Uuid::new_v4(),
                ExportFormat::Obj,
                UploadReference::default(),
            )
            .await;
        assert_eq!(job.status, ExportStatus::Queued);
        assert_eq!(job.progress_percent, 0);
    }

    #[tokio::test]
    async fn a_new_engine_lists_no_exports() {
        assert!(ExportEngine::new().list_exports(None).await.is_empty());
    }

    #[test]
    fn the_input_file_is_found_among_its_sidecars() {
        let data_dir = tempfile::tempdir().unwrap();
        let asset_id = Uuid::new_v4();
        let input_dir = data_dir.path().join(asset_id.to_string()).join("input");
        std::fs::create_dir_all(&input_dir).unwrap();
        for name in ["cloud.prj", "cloud.las", "notes.txt", "cloud.xml"] {
            std::fs::write(input_dir.join(name), b"").unwrap();
        }

        assert_eq!(
            find_input_point_clouds(data_dir.path(), asset_id).unwrap(),
            [input_dir.join("cloud.las")]
        );
    }

    /// Write a small point cloud as the asset's input upload.
    fn write_input_cloud(data_dir: &std::path::Path, asset_id: Uuid, coords: &[(f64, f64, f64)]) {
        let input_dir = data_dir.join(asset_id.to_string()).join("input");
        std::fs::create_dir_all(&input_dir).unwrap();
        let points: Vec<tiletopia_ingest::Point3D> = coords
            .iter()
            .map(|&(x, y, z)| tiletopia_ingest::Point3D {
                x,
                y,
                z,
                r: 0,
                g: 0,
                b: 0,
                classification: 1,
                intensity: 100,
            })
            .collect();
        write_las(
            &input_dir.join("cloud.las"),
            &PointsForExport {
                points,
                is_wgs84: false,
            },
        )
        .unwrap();
    }

    async fn export_to_file(
        data_dir: &std::path::Path,
        asset_id: Uuid,
        format: ExportFormat,
        upload: UploadReference,
    ) -> std::path::PathBuf {
        let db = seeded::database(data_dir).await;
        let engine = ExportEngine::new();
        let job = engine
            .create_export(Uuid::new_v4(), asset_id, format, upload)
            .await;
        engine
            .execute_export(job.id, &db, data_dir, claim_in(data_dir).await)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_export_las_writes_valid_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        write_input_cloud(
            tmp.path(),
            asset_id,
            &[(1.0, 2.0, 3.0), (4.0, 5.0, 6.0), (7.0, 8.0, 9.0)],
        );

        let out = export_to_file(
            tmp.path(),
            asset_id,
            ExportFormat::Las,
            UploadReference::default(),
        )
        .await;
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[0..4], b"LASF", "LAS signature");

        let mut reader = las::Reader::from_path(&out).unwrap();
        assert!(!reader.header().point_format().is_compressed);
        assert_eq!(reader.read_all().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_export_obj_writes_vertices() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        write_input_cloud(tmp.path(), asset_id, &[(1.0, 2.0, 3.0), (4.0, 5.0, 6.0)]);

        let out = export_to_file(
            tmp.path(),
            asset_id,
            ExportFormat::Obj,
            UploadReference::default(),
        )
        .await;
        let body = std::fs::read_to_string(&out).unwrap();
        let vertices: Vec<&str> = body.lines().filter(|l| l.starts_with("v ")).collect();
        assert_eq!(vertices.len(), 2);
        assert_eq!(vertices[0], "v 1 2 3");
    }

    #[tokio::test]
    async fn test_export_laz_is_compressed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        write_input_cloud(tmp.path(), asset_id, &[(1.0, 2.0, 3.0), (4.0, 5.0, 6.0)]);

        let out = export_to_file(
            tmp.path(),
            asset_id,
            ExportFormat::Laz,
            UploadReference::default(),
        )
        .await;
        assert_eq!(out.extension().unwrap(), "laz");

        let mut reader = las::Reader::from_path(&out).unwrap();
        assert!(
            reader.header().point_format().is_compressed,
            "laz compressed"
        );
        assert_eq!(reader.read_all().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_cloud_placed_by_the_uploads_crs_is_exported_in_wgs84_with_its_colours() {
        use tiletopia_ingest::UploadCrs;
        use tiletopia_ingest::crs_detect::{DetectedCrs, detect_crs};

        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        let input_dir = tmp.path().join(asset_id.to_string()).join("input");
        std::fs::create_dir_all(&input_dir).unwrap();
        let point = |x, y, z| tiletopia_ingest::Point3D {
            x,
            y,
            z,
            r: 200,
            g: 120,
            b: 40,
            classification: 2,
            intensity: 7,
        };
        write_las(
            &input_dir.join("cloud.las"),
            &PointsForExport {
                points: vec![
                    point(465_000.0, 5_248_000.0, 400.0),
                    point(465_100.0, 5_248_200.0, 410.0),
                ],
                is_wgs84: false,
            },
        )
        .unwrap();

        let placed = export_to_file(
            tmp.path(),
            asset_id,
            ExportFormat::Las,
            UploadReference {
                crs: Some(UploadCrs {
                    system: DetectedCrs::Epsg(32632),
                    overrides_the_files: false,
                }),
                heights: None,
            },
        )
        .await;
        assert_eq!(detect_crs(&placed), DetectedCrs::Wgs84);
        let points = tiletopia_ingest::read_point_cloud(&placed).unwrap();
        // cs2cs -d 10 EPSG:32632 EPSG:4326, which prints latitude first
        for (point, [latitude, longitude, height]) in points.iter().zip([
            [47.384_519_152_3, 8.536_290_908_9, 400.0],
            [47.386_324_076_3, 8.537_600_010_2, 410.0],
        ]) {
            assert!((point.x - longitude).abs() < 1e-8, "{point:?}");
            assert!((point.y - latitude).abs() < 1e-8, "{point:?}");
            assert!((point.z - height).abs() < 1e-6, "{point:?}");
            assert_eq!([point.r, point.g, point.b], [200, 120, 40]);
        }
        assert_eq!(points.len(), 2);

        let unplaced = export_to_file(
            tmp.path(),
            asset_id,
            ExportFormat::Las,
            UploadReference::default(),
        )
        .await;
        assert_eq!(detect_crs(&unplaced), DetectedCrs::Unknown);
    }

    async fn failed_export_reason(
        data_dir: &std::path::Path,
        asset_id: Uuid,
        format: ExportFormat,
    ) -> String {
        let db = seeded::database(data_dir).await;
        let engine = ExportEngine::new();
        let job = engine
            .create_export(Uuid::new_v4(), asset_id, format, UploadReference::default())
            .await;
        let reason = engine
            .execute_export(job.id, &db, data_dir, claim_in(data_dir).await)
            .await
            .unwrap_err();
        assert_eq!(
            engine.get_export(job.id).await.unwrap().status,
            ExportStatus::Failed(reason.clone())
        );
        reason
    }

    #[tokio::test]
    async fn a_terrain_export_of_an_asset_with_no_dem_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        write_input_cloud(tmp.path(), asset_id, &[(1.0, 2.0, 3.0), (4.0, 5.0, 6.0)]);

        let reason = failed_export_reason(tmp.path(), asset_id, ExportFormat::TerrainBundle).await;
        assert!(reason.contains("has no DEM"), "{reason}");
    }

    #[tokio::test]
    async fn a_tileset_export_of_an_asset_with_no_tileset_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let reason =
            failed_export_reason(tmp.path(), Uuid::new_v4(), ExportFormat::Tiles3DZip).await;
        assert!(reason.contains("3D tileset"), "{reason}");
    }

    #[tokio::test]
    async fn every_point_format_refuses_a_cloud_with_no_points() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        let input_dir = tmp.path().join(asset_id.to_string()).join("input");
        std::fs::create_dir_all(&input_dir).unwrap();
        std::fs::write(
            input_dir.join("cloud.ply"),
            "ply\nformat ascii 1.0\nelement vertex 0\nproperty float x\nproperty float y\n\
             property float z\nend_header\n",
        )
        .unwrap();

        for format in [ExportFormat::Las, ExportFormat::Laz, ExportFormat::Obj] {
            let reason = failed_export_reason(tmp.path(), asset_id, format.clone()).await;
            assert!(reason.contains("no points"), "{format:?}: {reason}");
        }
    }

    #[tokio::test]
    async fn a_tileset_export_has_child_tilesets_and_none_of_the_other_asset_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        let tileset_dir = write_tiled_asset(tmp.path(), asset_id).await;
        for (name, contents) in [
            ("data/RC0000.glb", "mago tile"),
            ("ifc-pieces/0/tileset.json", "piece tileset"),
            ("mesh-batches/1/tiles/root.glb", "batch tile"),
            ("elements.sqlite", "element store"),
            ("ids/report.json", "IDS report"),
        ] {
            let path = tileset_dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        let out = export_to_file(
            tmp.path(),
            asset_id,
            ExportFormat::Tiles3DZip,
            UploadReference::default(),
        )
        .await;

        let mut names = zip_entries(&out);
        names.sort();
        assert_eq!(
            names,
            [
                "data/RC0000.glb",
                "ifc-pieces/0/tileset.json",
                "mesh-batches/1/tiles/root.glb",
                "tiles/0.glb",
                "tileset.json",
            ]
        );
        assert_eq!(
            exported_file(tmp.path(), out_job_id(&out)),
            Some(out.clone())
        );
    }

    /// Stage an asset directory the way a finished tiling job leaves one.
    async fn write_tiled_asset(data_dir: &std::path::Path, asset_id: Uuid) -> std::path::PathBuf {
        let db = seeded::database(data_dir).await;
        let input_dir = data_dir.join(asset_id.to_string()).join("input");
        std::fs::create_dir_all(&input_dir).unwrap();
        std::fs::write(input_dir.join("cloud.las"), b"the original upload").unwrap();
        seeded::live_tileset_dir(&db, data_dir, asset_id).await
    }

    fn zip_entries(path: &std::path::Path) -> Vec<String> {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect()
    }

    #[tokio::test]
    async fn test_export_offline_viewer_bundles_the_page_and_the_tiles() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asset_id = Uuid::new_v4();
        write_tiled_asset(tmp.path(), asset_id).await;

        let out = export_to_file(
            tmp.path(),
            asset_id,
            ExportFormat::OfflineViewer,
            UploadReference::default(),
        )
        .await;
        assert_eq!(out.file_name().unwrap(), "offline_viewer.zip");

        let names = zip_entries(&out);
        for expected in [
            "index.html",
            "serve.py",
            "tiles/tileset.json",
            "tiles/tiles/0.glb",
        ] {
            assert!(names.contains(&expected.to_string()), "{names:?}");
        }
        // the upload the tiles were built from is not part of a viewer bundle
        assert!(
            !names.iter().any(|name| name.contains("cloud.las")),
            "{names:?}"
        );

        // and the staging directory is gone, so the download finds one file
        assert_eq!(
            exported_file(tmp.path(), out_job_id(&out)),
            Some(out.clone())
        );

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut html = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("index.html").unwrap(), &mut html)
            .unwrap();
        assert!(html.contains("./tiles/tileset.json"), "{html}");
        assert!(html.contains(&asset_id.to_string()), "{html}");
    }

    /// The job id owns the output directory the encoded file sits in.
    fn out_job_id(out: &std::path::Path) -> Uuid {
        Uuid::parse_str(out.parent().unwrap().file_name().unwrap().to_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn test_export_offline_viewer_of_an_untiled_asset_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = seeded::database(tmp.path()).await;
        let engine = ExportEngine::new();
        let job = engine
            .create_export(
                Uuid::new_v4(),
                Uuid::new_v4(),
                ExportFormat::OfflineViewer,
                UploadReference::default(),
            )
            .await;

        let reason = engine
            .execute_export(job.id, &db, tmp.path(), claim_in(tmp.path()).await)
            .await
            .unwrap_err();
        assert!(reason.contains("no tiles to view"), "{reason}");
    }

    #[tokio::test]
    async fn test_export_missing_input_fails_structured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = seeded::database(tmp.path()).await;
        let asset_id = Uuid::new_v4();
        let engine = ExportEngine::new();
        let job = engine
            .create_export(
                Uuid::new_v4(),
                asset_id,
                ExportFormat::Las,
                UploadReference::default(),
            )
            .await;

        let result = engine
            .execute_export(job.id, &db, tmp.path(), claim_in(tmp.path()).await)
            .await;
        assert!(result.is_err());

        let updated = engine.get_export(job.id).await.unwrap();
        assert!(matches!(updated.status, ExportStatus::Failed(_)));
    }

    /// A finished export stops being downloadable once its `expires_at` passes,
    /// and both reads report that without anything having swept in between.
    #[tokio::test]
    async fn a_ready_export_past_its_expiry_reads_back_expired() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = seeded::database(tmp.path()).await;
        let tenant = Uuid::new_v4();
        let asset_id = Uuid::new_v4();
        write_input_cloud(tmp.path(), asset_id, &[(1.0, 2.0, 3.0), (4.0, 5.0, 6.0)]);
        let engine = ExportEngine::new();
        let job = engine
            .create_export(
                tenant,
                asset_id,
                ExportFormat::Obj,
                UploadReference::default(),
            )
            .await;
        engine
            .execute_export(job.id, &db, tmp.path(), claim_in(tmp.path()).await)
            .await
            .unwrap();
        assert_eq!(
            engine.get_export(job.id).await.unwrap().status,
            ExportStatus::Ready
        );

        engine
            .set_expires_at(job.id, Timestamp::now() - SignedDuration::from_secs(1))
            .await;

        assert_eq!(
            engine.get_export(job.id).await.unwrap().status,
            ExportStatus::Expired
        );
        let listed = engine.list_exports(Some(tenant)).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, ExportStatus::Expired);
    }

    /// Nothing but a finished export expires: a job still encoding when its
    /// expiry passes keeps running rather than reading as retired.
    #[tokio::test]
    async fn expiry_leaves_a_job_that_never_finished_alone() {
        let engine = ExportEngine::new();
        let job = engine
            .create_export(
                Uuid::new_v4(),
                Uuid::new_v4(),
                ExportFormat::Obj,
                UploadReference::default(),
            )
            .await;
        engine
            .set_expires_at(job.id, Timestamp::now() - SignedDuration::from_hours(24))
            .await;

        assert_eq!(
            engine.get_export(job.id).await.unwrap().status,
            ExportStatus::Queued
        );
    }
}
