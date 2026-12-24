use std::path::{Path, PathBuf};

use tiletopia_capture::LEAST_FREE_DISK_BYTES;

use crate::hosted_documents::DOCUMENT_DIRECTORY;
use crate::offline_export::tileset_files;
use crate::terrain_bundle::asset_bundle_dir;
use crate::tiling_output::linked_files;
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

pub(crate) fn refuse_full_disk(directory: &Path) -> Result<(), String> {
    let free_disk_bytes = fs4::available_space(directory)
        .map_err(|error| format!("reading the free disk space failed: {error}"))?;
    if free_disk_bytes < LEAST_FREE_DISK_BYTES {
        return Err(format!(
            "the server has {free_disk_bytes} bytes of free disk, and copying stops under {LEAST_FREE_DISK_BYTES}"
        ));
    }
    Ok(())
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

pub(crate) async fn hosted_files(
    state: &AppState,
    asset: &Asset,
    staging: &Path,
) -> Result<Vec<AssetFile>, String> {
    if asset.asset_type == AssetType::Imagery {
        imagery::write_tms_tiles(state, asset, staging).await?;
    } else {
        let asset_dir = state.data_dir.join(asset.id.to_string());
        let bundle_dir = asset_bundle_dir(&state.data_dir, asset.id);
        let asset_type = asset.asset_type.clone();
        let links = staging.to_path_buf();
        tokio::task::spawn_blocking(move || {
            linked_files(
                || match asset_type {
                    AssetType::Terrain => files_below(&bundle_dir),
                    AssetType::Czml => files_below(&asset_dir.join("input")),
                    AssetType::Kml | AssetType::Geojson => {
                        files_below(&asset_dir.join(DOCUMENT_DIRECTORY))
                    }
                    _ => tileset_files(&asset_dir),
                },
                &links,
            )
        })
        .await
        .map_err(|error| format!("listing the files stopped: {error}"))?
        .map_err(|error| format!("reading the files of asset {} failed: {error}", asset.id))?;
    }
    let files = files_below(staging)
        .map_err(|error| format!("reading the files of asset {} failed: {error}", asset.id))?;
    if files.is_empty() {
        return Err(format!("asset {} has no files to copy", asset.id));
    }
    Ok(files)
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
