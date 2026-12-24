use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock};

use tiletopia_core::tiling_progress::TilingStopped;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::asset_files::{AssetFile, files_below};
use crate::terrain_bundle;

const TILING_DIRECTORY: &str = "tiling-in-progress";
pub(crate) const TILESET_FILE: &str = "tileset.json";
const IMAGERY_DIRECTORY: &str = "imagery";

pub(crate) fn tiling_dir(asset_dir: &Path) -> PathBuf {
    asset_dir.join(TILING_DIRECTORY)
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

pub(crate) fn remove_unfinished_tiles(asset_dir: &Path) -> Result<(), String> {
    let directory = tiling_dir(asset_dir);
    remove_entry(&directory)
        .map_err(|error| format!("could not remove {}: {error}", directory.display()))
}

// a terrain bundle is removed before the new one is renamed, and a listing taken in between misses files
static PUBLISHED_FILES: RwLock<()> = RwLock::new(());

pub(crate) fn while_files_are_replaced<T>(replace: impl FnOnce() -> T) -> T {
    let _no_listing = PUBLISHED_FILES
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    replace()
}

pub(crate) fn linked_files(
    list: impl FnOnce() -> std::io::Result<Vec<AssetFile>>,
    directory: &Path,
) -> std::io::Result<Vec<AssetFile>> {
    {
        let _no_publishing = PUBLISHED_FILES
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        for file in list()? {
            let link = directory.join(&file.name);
            if let Some(parent) = link.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // tilers never write into a published file, so a hard link keeps its bytes through a new tiling
            std::fs::hard_link(&file.path, link)?;
        }
    }
    files_below(directory)
}

pub(crate) fn publish_layer(asset_dir: &Path) -> Result<(), String> {
    let directory = tiling_dir(asset_dir);
    replace_entries(&directory, asset_dir)
        .map_err(|error| format!("could not publish {}: {error}", directory.display()))
}

fn replace_entries(directory: &Path, asset_dir: &Path) -> std::io::Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let published = asset_dir.join(entry.file_name());
        remove_entry(&published)?;
        std::fs::rename(entry.path(), published)?;
    }
    std::fs::remove_dir(directory)
}

pub(crate) fn has_finished_layer(data_dir: &Path, asset_id: Uuid) -> bool {
    data_dir
        .join(asset_id.to_string())
        .join(IMAGERY_DIRECTORY)
        .exists()
        || terrain_bundle::asset_bundle_dir(data_dir, asset_id).exists()
}

#[derive(Default)]
pub(crate) struct JobProgress {
    // the bits of positive floats order as the floats do, so fetch_max keeps the furthest report
    fraction_bits: AtomicU64,
}

impl JobProgress {
    pub(crate) fn report(
        &self,
        fraction: f64,
        cancellation: &CancellationToken,
    ) -> Result<(), TilingStopped> {
        if cancellation.is_cancelled() {
            return Err(TilingStopped);
        }
        self.fraction_bits
            .fetch_max(fraction.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn fraction(&self) -> f64 {
        f64::from_bits(self.fraction_bits.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_files_keep_the_bundle_they_were_listed_in() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("staged");
        let bundle = dir.path().join("bundle");
        let publish_bundle = |text: &str| {
            std::fs::create_dir_all(staged.join("0/0")).unwrap();
            std::fs::write(staged.join("0/0/0.terrain"), text).unwrap();
            std::fs::write(staged.join("layer.json"), text).unwrap();
            terrain_bundle::replace_bundle(&staged, &bundle).unwrap();
        };
        publish_bundle("bundle 0");
        let is_done = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for number in 1..200 {
                    publish_bundle(&format!("bundle {number}"));
                }
                is_done.store(true, Ordering::Relaxed);
            });
            let mut listings = 0;
            while !is_done.load(Ordering::Relaxed) {
                let links = dir.path().join(format!("links-{listings}"));
                let files = linked_files(|| files_below(&bundle), &links).unwrap();
                let texts: Vec<String> = files
                    .iter()
                    .map(|file| std::fs::read_to_string(&file.path).unwrap())
                    .collect();
                assert_eq!(texts.len(), 2);
                assert_eq!(texts[0], texts[1]);
                listings += 1;
            }
            assert!(listings > 0);
        });
    }

    #[test]
    fn progress_never_goes_back() {
        let progress = JobProgress::default();
        let cancellation = CancellationToken::new();
        progress.report(0.6, &cancellation).unwrap();
        progress.report(0.2, &cancellation).unwrap();
        assert_eq!(progress.fraction(), 0.6);

        cancellation.cancel();
        assert_eq!(progress.report(0.9, &cancellation), Err(TilingStopped));
        assert_eq!(progress.fraction(), 0.6);
    }
}
