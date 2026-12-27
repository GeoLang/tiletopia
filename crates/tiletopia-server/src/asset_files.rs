use std::path::{Path, PathBuf};

use tiletopia_capture::LEAST_FREE_DISK_BYTES;
use uuid::Uuid;

use crate::hosted_documents::DOCUMENT_DIRECTORY;
use crate::offline_export::tileset_files;
use crate::tilings::{LiveTiling, live_tiling, refuse_replaced_tiling};
use crate::upload::slash_separated;
use crate::{AppState, Asset, AssetStatus, AssetType, imagery};

#[derive(Debug)]
pub(crate) struct AssetFile {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) bytes: u64,
}

pub(crate) fn has_hosted_files(asset: &Asset) -> bool {
    matches!(asset.status, AssetStatus::Ready)
}

pub(crate) fn disk_for_new_files(directory: &Path) -> Result<u64, String> {
    let free_disk_bytes = fs4::available_space(directory)
        .map_err(|error| format!("reading the free disk space failed: {error}"))?;
    if free_disk_bytes < LEAST_FREE_DISK_BYTES {
        return Err(format!(
            "the server has {free_disk_bytes} bytes of free disk, and it keeps {LEAST_FREE_DISK_BYTES} free"
        ));
    }
    Ok(free_disk_bytes - LEAST_FREE_DISK_BYTES)
}

pub(crate) fn refuse_full_disk(directory: &Path) -> Result<(), String> {
    disk_for_new_files(directory).map(drop)
}

pub(crate) fn files_below(directory: &Path) -> std::io::Result<Vec<AssetFile>> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in std::fs::read_dir(&current)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(directory)
                .expect("a file found below a directory starts with its path");
            files.push(AssetFile {
                name: slash_separated(relative),
                bytes: std::fs::metadata(&path)?.len(),
                path,
            });
        }
    }
    files.sort_by(|first, second| first.name.cmp(&second.name));
    Ok(files)
}

pub(crate) struct HostedFiles {
    pub(crate) files: Vec<AssetFile>,
    pub(crate) tiling: Option<LiveTiling>,
}

async fn listed_files(
    asset_id: Uuid,
    list: impl FnOnce() -> std::io::Result<Vec<AssetFile>> + Send + 'static,
) -> Result<Vec<AssetFile>, String> {
    let files = tokio::task::spawn_blocking(list)
        .await
        .map_err(|error| format!("listing the files stopped: {error}"))?
        .map_err(|error| format!("reading the files of asset {asset_id} failed: {error}"))?;
    if files.is_empty() {
        return Err(format!("asset {asset_id} has no files to copy"));
    }
    Ok(files)
}

pub(crate) async fn hosted_files(
    state: &AppState,
    asset: &Asset,
    staging: &Path,
) -> Result<HostedFiles, String> {
    let asset_dir = state.data_dir.join(asset.id.to_string());
    let directory = match asset.asset_type {
        AssetType::Imagery => {
            imagery::write_tms_tiles(state, asset, staging).await?;
            staging.to_path_buf()
        }
        AssetType::Czml => asset_dir.join("input"),
        AssetType::Kml | AssetType::Geojson => asset_dir.join(DOCUMENT_DIRECTORY),
        AssetType::Terrain
        | AssetType::PointCloud
        | AssetType::Model
        | AssetType::Vector
        | AssetType::Voxels => {
            let tiling = live_tiling(&state.db, &state.data_dir, asset.id)
                .await
                .map_err(|error| {
                    format!("reading the tiling of asset {} failed: {error}", asset.id)
                })?
                .ok_or_else(|| format!("asset {} has no files to copy", asset.id))?;
            let directory = tiling.directory.clone();
            let is_terrain = asset.asset_type == AssetType::Terrain;
            let files = listed_files(asset.id, move || {
                if is_terrain {
                    files_below(&directory)
                } else {
                    tileset_files(&directory)
                }
            })
            .await;
            refuse_replaced_tiling(&state.db, Some(&tiling)).await?;
            return Ok(HostedFiles {
                files: files?,
                tiling: Some(tiling),
            });
        }
    };
    Ok(HostedFiles {
        files: listed_files(asset.id, move || files_below(&directory)).await?,
        tiling: None,
    })
}

const ZIP_COPY_BYTES: usize = 1024 * 1024;

pub(crate) fn zip_files(
    files: &[AssetFile],
    zip_path: &Path,
    mut on_bytes_copied: impl FnMut(u64) -> Result<(), String>,
) -> Result<(), String> {
    use std::io::{Read, Write};

    let write_failed = |error: std::io::Error| format!("Write error: {error}");
    let zip_file = std::fs::File::create(zip_path).map_err(write_failed)?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(zip_file));
    let mut buffer = vec![0; ZIP_COPY_BYTES];
    for file in files {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            // entries over 4 GiB need zip64 fields in their header
            .large_file(file.bytes > u64::from(u32::MAX));
        zip.start_file(file.name.as_str(), options)
            .map_err(|error| error.to_string())?;
        let read_failed = |error: std::io::Error| format!("Read error: {}: {error}", file.name);
        let mut source = std::fs::File::open(&file.path).map_err(read_failed)?;
        loop {
            let read = source.read(&mut buffer).map_err(read_failed)?;
            if read == 0 {
                break;
            }
            zip.write_all(&buffer[..read]).map_err(write_failed)?;
            on_bytes_copied(read as u64)?;
        }
    }
    let mut written = zip.finish().map_err(|error| error.to_string())?;
    written.flush().map_err(write_failed)
}
