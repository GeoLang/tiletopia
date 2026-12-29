use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::StatusCode;
use geoplumb::caps::ValueKind;
use geoplumb_server::raster_op::{BuildingsPlan, BuildingsRun, RasterOpRequest, find_buildings_op};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::hosted_documents::{DOCUMENT_DIRECTORY, GEOJSON_DOCUMENT};
use crate::imagery;
use crate::raster_ops::{Refusal, ResultGrid, SUMMARY_DOCUMENT, create_directory_of, not_written};
use crate::tile_cache::setting_text;
use crate::tiling_output::JobProgress;

pub(crate) const BUILDINGS_FORMAT: &str = "buildings";
const MODEL_VAR: &str = "TILETOPIA_BUILDINGS_MODEL";
const RUNTIME_VAR: &str = "ORT_DYLIB_PATH";
const PARTS_DIRECTORY: &str = "building-parts";
const PART_COUNT_FILE: &str = "count";
pub(crate) const NO_MODEL: &str = "this server has no model to find buildings with";
const LONGEST_PART: Duration = Duration::from_secs(180);
const PARTS_READ_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct BuildingModel {
    model: PathBuf,
    runtime: PathBuf,
}

impl BuildingModel {
    pub(crate) fn add_to(&self, command: &mut tokio::process::Command) {
        command
            .env(MODEL_VAR, &self.model)
            .env(RUNTIME_VAR, &self.runtime);
    }
}

// none when the server is not set up to find buildings
pub(crate) fn model_from_env() -> Result<Option<BuildingModel>, String> {
    let Some(model) = setting_text(MODEL_VAR) else {
        return Ok(None);
    };
    let runtime = setting_text(RUNTIME_VAR)
        .ok_or_else(|| format!("{MODEL_VAR} is set, so {RUNTIME_VAR} has to name ONNX Runtime"))?;
    for (name, path) in [(MODEL_VAR, &model), (RUNTIME_VAR, &runtime)] {
        if !Path::new(path).is_file() {
            return Err(format!("{name} is {path:?}, which is not a file"));
        }
    }
    Ok(Some(BuildingModel {
        model: model.into(),
        runtime: runtime.into(),
    }))
}

pub fn check_model_setting() -> Result<(), String> {
    model_from_env().map(|_| ())
}

pub(crate) fn listed_op() -> Result<Option<Value>, String> {
    Ok(model_from_env()?.map(|_| find_buildings_op()))
}

pub(crate) fn refuse_without_a_model() -> Result<(), Refusal> {
    match model_from_env() {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(Refusal::new(StatusCode::NOT_IMPLEMENTED, NO_MODEL)),
        Err(error) => Err(Refusal::server(NO_MODEL, error)),
    }
}

pub(crate) fn stalled() -> String {
    format!(
        "a part of the area was not finished in {} minutes, try again when the server has less to do",
        LONGEST_PART.as_secs() / 60
    )
}

pub(crate) fn is_find_buildings(op: &Value) -> bool {
    op["kind"] == "find_buildings"
}

pub(crate) fn terrain_is_no_photo() -> Refusal {
    Refusal::new(
        StatusCode::BAD_REQUEST,
        "terrain has heights, and this op reads an aerial photo",
    )
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BuildingsWork {
    pub(crate) photo: Uuid,
    pub(crate) request: RasterOpRequest,
}

pub(crate) struct CheckedPhoto {
    pub(crate) grid: ResultGrid,
    pub(crate) memory_bytes: u64,
}

fn parts_dir(asset_dir: &Path) -> PathBuf {
    asset_dir.join(PARTS_DIRECTORY)
}

pub(crate) async fn remove_parts(asset_dir: &Path) {
    let directory = parts_dir(asset_dir);
    if let Err(error) = tokio::fs::remove_dir_all(&directory).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::error!("could not remove {}: {error}", directory.display());
    }
}

impl BuildingsWork {
    fn plan(&self, data_dir: &Path) -> Result<BuildingsPlan, Refusal> {
        let asset_dir = data_dir.join(self.photo.to_string());
        let unusable = |reason: String| {
            let reason = format!("the photo cannot be used: {reason}");
            Refusal::new(StatusCode::BAD_REQUEST, reason)
        };
        let photo = imagery::raster_source_for_neighbours(&asset_dir, ValueKind::Continuous)
            .map_err(unusable)?;
        let stored_format = imagery::stored_format(&asset_dir).map_err(unusable)?;
        Ok(BuildingsPlan::new(photo, stored_format, &self.request)?)
    }

    pub(crate) fn check(
        &self,
        data_dir: &Path,
        most_memory_bytes: u64,
    ) -> Result<CheckedPhoto, Refusal> {
        let plan = self.plan(data_dir)?;
        let memory_bytes = plan.memory_bytes();
        if memory_bytes > most_memory_bytes {
            let reason = format!(
                "finding buildings takes {} MiB of memory, and a job on this server gets {} MiB",
                memory_bytes >> 20,
                most_memory_bytes >> 20
            );
            return Err(Refusal::new(StatusCode::BAD_REQUEST, reason));
        }
        Ok(CheckedPhoto {
            grid: ResultGrid::new(plan.crs(), plan.grid())?,
            memory_bytes,
        })
    }

    pub(crate) async fn write(&self, data_dir: &Path, output_dir: &Path) -> Result<(), String> {
        let model = model_from_env()?.ok_or(NO_MODEL)?;
        let plan = self.plan(data_dir).map_err(|refusal| refusal.reason)?;
        let run = plan.open(&model.model)?;
        let asset_dir = output_dir
            .parent()
            .expect("the output is in the directory of the asset");
        let parts = parts_dir(asset_dir);
        std::fs::create_dir_all(&parts).map_err(not_written)?;
        std::fs::write(parts.join(PART_COUNT_FILE), run.parts().to_string())
            .map_err(not_written)?;
        let file = output_dir.join(DOCUMENT_DIRECTORY).join(GEOJSON_DOCUMENT);
        create_directory_of(&file)?;
        let summary = run.write(&parts, &file).await?;
        let summary = serde_json::to_string(&summary).map_err(not_written)?;
        std::fs::write(file.with_file_name(SUMMARY_DOCUMENT), summary).map_err(not_written)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Parts {
    finished: usize,
    count: usize,
}

impl Parts {
    // none until the process has opened the model
    fn read(directory: &Path) -> Option<Parts> {
        let count = std::fs::read_to_string(directory.join(PART_COUNT_FILE)).ok()?;
        Some(Parts {
            finished: BuildingsRun::finished_parts(directory).ok()?,
            count: count.parse().ok()?,
        })
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum StoppedBetweenParts {
    GaveWay,
    Stalled,
}

pub(crate) struct PartsWatch<'a> {
    pub(crate) asset_dir: &'a Path,
    pub(crate) give_way: &'a CancellationToken,
    pub(crate) progress: &'a JobProgress,
}

impl PartsWatch<'_> {
    // a run gives way only after a part, so each turn it gets leaves less to do
    pub(crate) async fn until_it_has_to_stop(&self) -> StoppedBetweenParts {
        let directory = parts_dir(self.asset_dir);
        let mut last: Option<Parts> = None;
        let mut last_change = Instant::now();
        loop {
            tokio::time::sleep(PARTS_READ_INTERVAL).await;
            let now = Parts::read(&directory);
            if now == last {
                if last_change.elapsed() > LONGEST_PART {
                    return StoppedBetweenParts::Stalled;
                }
                continue;
            }
            let finished_one =
                matches!((last, now), (Some(last), Some(now)) if now.finished > last.finished);
            last = now;
            last_change = Instant::now();
            let Some(Parts { finished, count }) = now else {
                continue;
            };
            let share = finished as f64 / count as f64;
            // the outlines take seconds, so a run with all parts ends sooner than it gives way
            if finished_one && finished < count && self.give_way.is_cancelled() {
                return StoppedBetweenParts::GaveWay;
            }
            let _ = self.progress.report(share, &CancellationToken::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Run {
        asset_dir: tempfile::TempDir,
        give_way: CancellationToken,
        progress: JobProgress,
    }

    impl Run {
        fn with_parts(count: usize) -> Run {
            let asset_dir = tempfile::tempdir().unwrap();
            let parts = parts_dir(asset_dir.path());
            std::fs::create_dir(&parts).unwrap();
            std::fs::write(parts.join(PART_COUNT_FILE), count.to_string()).unwrap();
            Run {
                asset_dir,
                give_way: CancellationToken::new(),
                progress: JobProgress::default(),
            }
        }

        fn finish_part(&self, index: usize) {
            let part = parts_dir(self.asset_dir.path()).join(format!("{index}.mask"));
            std::fs::write(part, [0]).unwrap();
        }

        async fn stopped_within(&self, seconds: u64) -> Option<StoppedBetweenParts> {
            let watch = PartsWatch {
                asset_dir: self.asset_dir.path(),
                give_way: &self.give_way,
                progress: &self.progress,
            };
            let limit = Duration::from_secs(seconds);
            tokio::time::timeout(limit, watch.until_it_has_to_stop())
                .await
                .ok()
        }

        async fn finish_part_after(&self, index: usize, seconds: u64) {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            self.finish_part(index);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_gives_way_after_the_part_in_work() {
        let run = Run::with_parts(3);
        // of a run before this one
        run.finish_part(0);
        run.give_way.cancel();
        assert_eq!(run.stopped_within(60).await, None);
        assert!((run.progress.fraction() - 1.0 / 3.0).abs() < 1e-9);
        let (stopped, ()) = tokio::join!(run.stopped_within(60), run.finish_part_after(1, 20));
        assert_eq!(stopped, Some(StoppedBetweenParts::GaveWay));
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_with_all_parts_does_not_give_way() {
        let run = Run::with_parts(2);
        run.finish_part(0);
        run.give_way.cancel();
        let (stopped, ()) = tokio::join!(run.stopped_within(60), run.finish_part_after(1, 20));
        assert_eq!(stopped, None);
        assert_eq!(run.progress.fraction(), 1.0);
    }

    #[tokio::test(start_paused = true)]
    async fn each_part_has_three_minutes() {
        let run = Run::with_parts(4);
        let parts = async {
            for index in 0..3 {
                run.finish_part_after(index, 170).await;
            }
        };
        let (stopped, ()) = tokio::join!(run.stopped_within(510), parts);
        assert_eq!(stopped, None);
        assert_eq!(
            run.stopped_within(200).await,
            Some(StoppedBetweenParts::Stalled)
        );
    }
}
