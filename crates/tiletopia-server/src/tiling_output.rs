use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use tiletopia_core::tiling_progress::TilingStopped;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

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
