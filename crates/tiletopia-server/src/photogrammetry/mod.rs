mod node_odm;
mod photo_set;
pub(crate) mod placement;

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use axum::{Json, Router, routing::get};
use serde::{Deserialize, Serialize};
use tiletopia_capture::{CaptureWorkers, Placement, UpAxis};
use tiletopia_core::tiling_progress::{TilingProgress, TilingStopped};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

use crate::db::JobRecord;
use crate::elevation::JOB_BUDGET_BYTES;
use crate::job_queue::TiledAsset;
use crate::reality_capture::{self, CaptureModels};
use crate::upload::MAX_UPLOAD_BYTES;

pub(crate) use node_odm::RECONSTRUCTED_FRACTION;
pub use node_odm::{NODE_ODM_URL_ENV, NodeOdm, TIMEOUT_ENV};
pub(crate) use photo_set::check_photo_set;

pub const PHOTO_SET_EXTENSION: &str = "zip";

const RECONSTRUCTION_DIR: &str = "reconstruction";
const RESULT_ZIP: &str = "all.zip";
pub(crate) const DELETED_ASSET_ERROR: &str = "the asset was deleted during this job";
// odm writes the textured mesh and its pages here, and its utm zone and offset to coords.txt
const TEXTURING_DIR: &str = "odm_texturing";
const TEXTURED_MODEL: &str = "odm_textured_model_geo.obj";
const COORDS_FILE: &str = "odm_georeferencing/coords.txt";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhotogrammetryPreset {
    Fast,
    #[default]
    Default,
    HighQuality,
}

struct PresetSettings {
    feature_quality: &'static str,
    point_cloud_quality: &'static str,
    mesh_vertices: u32,
    mesh_octree_depth: u32,
}

impl PhotogrammetryPreset {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Default, Self::HighQuality];

    fn settings(self) -> PresetSettings {
        match self {
            Self::Fast => PresetSettings {
                feature_quality: "medium",
                point_cloud_quality: "low",
                mesh_vertices: 100_000,
                mesh_octree_depth: 10,
            },
            // odm's own defaults
            Self::Default => PresetSettings {
                feature_quality: "high",
                point_cloud_quality: "medium",
                mesh_vertices: 200_000,
                mesh_octree_depth: 11,
            },
            Self::HighQuality => PresetSettings {
                feature_quality: "ultra",
                point_cloud_quality: "high",
                mesh_vertices: 300_000,
                mesh_octree_depth: 12,
            },
        }
    }

    pub fn odm_options(self) -> serde_json::Value {
        let settings = self.settings();
        serde_json::json!([
            { "name": "feature-quality", "value": settings.feature_quality },
            { "name": "pc-quality", "value": settings.point_cloud_quality },
            { "name": "mesh-size", "value": settings.mesh_vertices },
            { "name": "mesh-octree-depth", "value": settings.mesh_octree_depth },
            // odm textures a second, 2.5D mesh for the orthophoto unless told to use the 3D one
            { "name": "use-3dmesh", "value": true },
            { "name": "skip-orthophoto", "value": true },
            { "name": "skip-report", "value": true },
        ])
    }
}

pub fn photogrammetry_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new().route("/api/v1/photogrammetry/presets", get(list_presets))
}

async fn list_presets() -> Json<serde_json::Value> {
    let presets: Vec<serde_json::Value> = PhotogrammetryPreset::ALL
        .into_iter()
        .map(|preset| serde_json::json!({ "name": preset, "odm_options": preset.odm_options() }))
        .collect();
    Json(serde_json::json!({ "presets": presets }))
}

pub fn is_photo_set(input_path: &Path) -> bool {
    input_path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(PHOTO_SET_EXTENSION))
}

fn stop_if_cancelled(cancellation: &CancellationToken) -> Result<(), String> {
    if cancellation.is_cancelled() {
        return Err(TilingStopped.to_string());
    }
    Ok(())
}

pub(crate) fn download_reconstruction(
    node: &NodeOdm,
    job: &JobRecord,
    asset_dir: &Path,
    cancellation: &CancellationToken,
    photo_transfer_slot: OwnedSemaphorePermit,
    report_progress: &dyn Fn(f64),
) -> Result<(), String> {
    stop_if_cancelled(cancellation)?;
    let work_dir = asset_dir.join(RECONSTRUCTION_DIR);
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir)
        .map_err(|e| format!("could not create {}: {e}", work_dir.display()))?;
    let outcome = node_odm::run_task(
        node,
        job,
        &work_dir.join(RESULT_ZIP),
        cancellation,
        photo_transfer_slot,
        report_progress,
    );
    if outcome.is_err() {
        let _ = std::fs::remove_dir_all(&work_dir);
    }
    outcome
}

pub(crate) fn tile_reconstruction(
    job: &JobRecord,
    asset_dir: &Path,
    output_dir: &Path,
    cancellation: &CancellationToken,
    progress: &TilingProgress<'_>,
) -> Result<TiledAsset, String> {
    let work_dir = asset_dir.join(RECONSTRUCTION_DIR);
    let outcome = stop_if_cancelled(cancellation)
        .and_then(|()| tile_downloaded_result(job, output_dir, &work_dir, cancellation, progress));
    let _ = std::fs::remove_dir_all(&work_dir);
    outcome
}

fn tile_downloaded_result(
    job: &JobRecord,
    output_dir: &Path,
    work_dir: &Path,
    cancellation: &CancellationToken,
    progress: &TilingProgress<'_>,
) -> Result<TiledAsset, String> {
    let result_zip = work_dir.join(RESULT_ZIP);
    extract_reconstruction(&result_zip, work_dir, cancellation)?;
    std::fs::remove_file(&result_zip)
        .map_err(|e| format!("could not remove {}: {e}", result_zip.display()))?;

    stop_if_cancelled(cancellation)?;
    let texturing_dir = work_dir.join(TEXTURING_DIR);
    let coords_path = work_dir.join(COORDS_FILE);
    let coords = std::fs::read_to_string(coords_path)
        .map_err(|e| format!("ODM wrote no {COORDS_FILE}, so the model has no placement: {e}"))?;
    let georeference = placement::parse_coords(&coords)?;

    let offset = [georeference.east_offset, georeference.north_offset, 0.0];
    let place = |center| {
        let frame = placement::GridFrame::around(georeference.crs.clone(), offset, center)?;
        Ok(Placement {
            root_transform: frame.east_north_up_to_ecef,
            place_vertices: Some(Box::new(move |positions| frame.place(positions))),
        })
    };
    let stats = reality_capture::tile_models(
        &CaptureModels {
            files: &[texturing_dir.join(TEXTURED_MODEL)],
            obj_up_axis: UpAxis::Z,
            refuses_untextured: true,
            place: &place,
            workers: CaptureWorkers::that_fit(JOB_BUDGET_BYTES, job.texture_compression),
        },
        job.mesh_compression,
        job.texture_compression,
        output_dir,
        progress,
    )
    .map_err(|e| format!("ODM's textured model: {e}"))?;
    Ok(TiledAsset {
        tiles_written: stats.tile_count,
        dropped_elements: None,
        source_points: vec![placement::source_point_of(
            georeference.crs.clone(),
            offset,
            stats.model_center,
        )],
    })
}

fn is_kept_result(path: &Path) -> bool {
    path == Path::new(COORDS_FILE) || path.parent() == Some(Path::new(TEXTURING_DIR))
}

fn extract_reconstruction(
    result_zip: &Path,
    work_dir: &Path,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let file = File::open(result_zip)
        .map_err(|e| format!("could not open {}: {e}", result_zip.display()))?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file))
        .map_err(|e| format!("NodeODM's result is not a readable zip: {e}"))?;
    let most_bytes = MAX_UPLOAD_BYTES as u64;
    let mut written = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| format!("NodeODM's result entry {index}: {e}"))?;
        if !entry.is_file() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| format!("NodeODM's result entry {index}: {e}"))?
            .into_owned();
        let path = entry.enclosed_name().ok_or_else(|| {
            format!("NodeODM's result names {name}, which leaves its own directory")
        })?;
        if !is_kept_result(&path) {
            continue;
        }
        stop_if_cancelled(cancellation)?;
        let target = work_dir.join(&path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
        let mut out = File::create(&target)
            .map_err(|e| format!("could not create {}: {e}", target.display()))?;
        let allowance = most_bytes - written + 1;
        written += std::io::copy(&mut (&mut entry).take(allowance), &mut out)
            .map_err(|e| format!("NodeODM's result entry {}: {e}", path.display()))?;
        if written > most_bytes {
            return Err(format!(
                "NodeODM's textured model unpacks to more than {most_bytes} bytes"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn extracting_a_result_after_the_delete_leaves_the_removed_directory_removed() {
        let dir = tempfile::tempdir().unwrap();
        let result_zip = dir.path().join(RESULT_ZIP);
        let mut writer = zip::ZipWriter::new(File::create(&result_zip).unwrap());
        writer
            .start_file(COORDS_FILE, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"WGS84 UTM 32N\n500000 10\n").unwrap();
        writer.finish().unwrap();
        let asset_dir = dir.path().join("deleted_asset");
        let cancellation = CancellationToken::new();

        extract_reconstruction(
            &result_zip,
            &asset_dir.join(RECONSTRUCTION_DIR),
            &cancellation,
        )
        .unwrap();
        assert!(
            asset_dir
                .join(RECONSTRUCTION_DIR)
                .join(COORDS_FILE)
                .exists()
        );
        std::fs::remove_dir_all(&asset_dir).unwrap();

        cancellation.cancel();
        let error = extract_reconstruction(
            &result_zip,
            &asset_dir.join(RECONSTRUCTION_DIR),
            &cancellation,
        )
        .unwrap_err();

        assert_eq!(error, TilingStopped.to_string());
        assert!(!asset_dir.exists());
    }

    #[test]
    fn presets_map_to_odm_options() {
        let option = |preset: PhotogrammetryPreset, name: &str| {
            preset
                .odm_options()
                .as_array()
                .unwrap()
                .iter()
                .find(|option| option["name"] == name)
                .map(|option| option["value"].clone())
                .unwrap_or_else(|| panic!("{preset:?} has no {name}"))
        };
        let expected = [
            (PhotogrammetryPreset::Fast, "medium", "low", 100_000, 10),
            (PhotogrammetryPreset::Default, "high", "medium", 200_000, 11),
            (
                PhotogrammetryPreset::HighQuality,
                "ultra",
                "high",
                300_000,
                12,
            ),
        ];
        for (preset, features, point_cloud, vertices, depth) in expected {
            assert_eq!(option(preset, "feature-quality"), features);
            assert_eq!(option(preset, "pc-quality"), point_cloud);
            assert_eq!(option(preset, "mesh-size"), vertices);
            assert_eq!(option(preset, "mesh-octree-depth"), depth);
            assert_eq!(option(preset, "use-3dmesh"), true);
            assert_eq!(option(preset, "skip-orthophoto"), true);
        }
    }

    #[test]
    fn preset_names_are_the_ones_uploads_send() {
        let names: Vec<serde_json::Value> = PhotogrammetryPreset::ALL
            .iter()
            .map(|preset| serde_json::json!(preset))
            .collect();
        assert_eq!(names, ["fast", "default", "high_quality"]);
    }

    #[test]
    fn only_the_textured_model_and_coords_are_kept_from_the_result() {
        assert!(is_kept_result(Path::new(COORDS_FILE)));
        assert!(is_kept_result(Path::new(
            "odm_texturing/odm_textured_model_geo.obj"
        )));
        assert!(!is_kept_result(Path::new(
            "odm_texturing/nir/odm_textured_model_geo.obj"
        )));
        assert!(!is_kept_result(Path::new(
            "odm_orthophoto/odm_orthophoto.tif"
        )));
    }
}
