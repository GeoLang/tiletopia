use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock};

use tiletopia_core::mesh_tiler::MESH_BATCH_DIRECTORY;
use tiletopia_core::tiling_progress::TilingStopped;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::asset_files::{AssetFile, files_below};
use crate::element_store;
use crate::job_queue::IFC_PIECE_DIRECTORY;
use crate::terrain_bundle;

const TILING_DIRECTORY: &str = "tiling-in-progress";
const TILESET_FILE: &str = "tileset.json";
const TILE_DIRECTORIES: [&str; 4] = ["tiles", "data", MESH_BATCH_DIRECTORY, IFC_PIECE_DIRECTORY];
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

// publishing removes and renames several entries, and a listing taken in between mixes two tilings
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

pub(crate) fn publish_tiles(asset_dir: &Path) -> Result<(), String> {
    let directory = tiling_dir(asset_dir);
    while_files_are_replaced(|| publish(&directory, asset_dir))
        .map_err(|error| format!("could not publish {}: {error}", directory.display()))
}

fn publish(directory: &Path, asset_dir: &Path) -> std::io::Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    let writes_tileset = directory.join(TILESET_FILE).exists();
    if writes_tileset {
        // an earlier tiling can have tile directories that this one did not write
        remove_entry(&asset_dir.join(TILESET_FILE))?;
        for name in TILE_DIRECTORIES {
            remove_entry(&asset_dir.join(name))?;
        }
        element_store::remove_store(asset_dir).map_err(std::io::Error::other)?;
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name() != TILESET_FILE {
            let published = asset_dir.join(entry.file_name());
            remove_entry(&published)?;
            std::fs::rename(entry.path(), published)?;
        }
    }
    if writes_tileset {
        std::fs::rename(directory.join(TILESET_FILE), asset_dir.join(TILESET_FILE))?;
    }
    std::fs::remove_dir(directory)
}

pub(crate) fn has_finished_tiles(data_dir: &Path, asset_id: Uuid) -> bool {
    let asset_dir = data_dir.join(asset_id.to_string());
    asset_dir.join(TILESET_FILE).exists()
        || asset_dir.join(IMAGERY_DIRECTORY).exists()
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
    fn published_tiles_replace_every_tile_of_the_tiling_before() {
        let dir = tempfile::tempdir().unwrap();
        let asset_dir = dir.path();
        for stale in [
            "tiles/old.glb",
            "mesh-batches/0/tileset.json",
            "input/a.obj",
        ] {
            let path = asset_dir.join(stale);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "old").unwrap();
        }
        std::fs::write(asset_dir.join("tileset.json"), "old").unwrap();
        let staged = tiling_dir(asset_dir);
        std::fs::create_dir_all(staged.join("tiles")).unwrap();
        std::fs::write(staged.join("tiles/root.glb"), "new").unwrap();
        std::fs::write(staged.join("tileset.json"), "new").unwrap();

        publish_tiles(asset_dir).unwrap();

        let read = |name: &str| std::fs::read_to_string(asset_dir.join(name));
        assert_eq!(read("tileset.json").unwrap(), "new");
        assert_eq!(read("tiles/root.glb").unwrap(), "new");
        assert!(read("tiles/old.glb").is_err());
        assert!(!asset_dir.join("mesh-batches").exists());
        assert_eq!(read("input/a.obj").unwrap(), "old");
        assert!(!staged.exists());
    }

    #[test]
    fn linked_files_keep_the_tiling_they_were_listed_in() {
        let dir = tempfile::tempdir().unwrap();
        let asset_dir = dir.path().join("asset");
        let write_tiling = |directory: &Path, text: &str| {
            std::fs::create_dir_all(directory.join("tiles")).unwrap();
            std::fs::write(directory.join("tiles/root.glb"), text).unwrap();
            std::fs::write(directory.join("tileset.json"), text).unwrap();
        };
        write_tiling(&asset_dir, "tiling 0");
        let is_done = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for tiling in 1..200 {
                    write_tiling(&tiling_dir(&asset_dir), &format!("tiling {tiling}"));
                    publish_tiles(&asset_dir).unwrap();
                }
                is_done.store(true, Ordering::Relaxed);
            });
            let mut listings = 0;
            while !is_done.load(Ordering::Relaxed) {
                let links = dir.path().join(format!("links-{listings}"));
                let files =
                    linked_files(|| crate::offline_export::tileset_files(&asset_dir), &links)
                        .unwrap();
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
