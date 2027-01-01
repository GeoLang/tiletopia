//! Async job queue for tiling operations.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::AssetType;
use crate::asset_failure::AssetFailure;
use crate::asset_files::files_below;
use crate::base_terrain::TerrainAccess;
use crate::building_jobs::{self, BUILDINGS_FORMAT};
use crate::citygml_tiling;
use crate::converted_models::ConvertedFrom;
use crate::db::{Database, JobRecord, JobStatus, ModelPlacement, QueuedJob};
use crate::dgn;
use crate::element_store;
use crate::elevation::{BuildSlots, JOB_BUDGET_BYTES};
use crate::global_terrain::GlobalGround;
use crate::image_periods::{self, IMAGE_PERIOD_FORMAT};
use crate::ion_upload::remove_dir_if_present;
use crate::job_schedule::{Admission, JobMemory, JobPlace, JobSchedule, QueuePass};
use crate::landxml_placement::{self, LandXmlPlacement, is_landxml};
use crate::navisworks;
use crate::photogrammetry::placement::convert_metres_to_units_of;
use crate::photogrammetry::{
    self, DELETED_ASSET_ERROR, NODE_ODM_URL_ENV, NodeOdm, PhotogrammetryPreset,
};
use crate::raster_ops::{self, OpRun, RASTER_OP_FORMAT};
use crate::raw_scenes::SCENE_FORMAT;
use crate::reality_capture;
use crate::revit;
use crate::scan_ops::keep_cleaned_scan;
use crate::source_options::SourceOptions;
use crate::terrain_bundle::LAYER_JSON;
use crate::terrain_mosaic::DemMeaning;
use crate::tiling_output::{self, JobProgress, TILESET_FILE, has_finished_layer, tiling_dir};
use crate::upload::{lowercase_extension, slash_separated};
use crate::user_storage::{AssetGrowth, MeasuredFiles, StorageClaim, UserStorage, measure};
use crate::vector_files;
use crate::webhooks::{WebhookEvent, WebhookQueue};
use crate::{imagery, raster_files, terrain_bundle, terrain_mosaic, tilings};
use tiletopia_capture::{CaptureError, CaptureWorkers, Ktx2AtlasSide, UpAxis};
use tiletopia_core::crs::{CrsDef, SourcePoint};
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::{MeshBatchTiles, MeshData as TiledMesh, TextureCompression};
use tiletopia_core::point_cloud_tiler::PointCompression;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::ifc_reader::{IfcMeshBatch, MapConversionPlacement, SitePlacement};
use tiletopia_ingest::landxml_reader;
use tiletopia_ingest::splat_reader;
use tiletopia_ingest::{
    UploadCrs, UploadReference, crs_detect::DetectedCrs, crs_detect::parse_crs_definition,
};

pub(crate) const IFC_PIECE_DIRECTORY: &str = "ifc-pieces";

/// What a native mesh job says when nothing tells it where the model sits.
const NO_PLACEMENT_ERROR: &str = "the native mesh tiler has no coordinates for this model: \
     upload it with longitude and latitude";

// a small spz can name billions of splats, and this many take 16 GB of temporary disk
pub(crate) const MAXIMUM_SPLATS_PER_JOB: u64 = 100_000_000;

const INPUT_GONE_ERROR: &str =
    "the server restarted during this job and its input is gone, upload the asset again";

// deploys that restart the server count as well as jobs that end the process
const MOST_STARTS: u32 = 3;
const PROGRESS_WRITE_INTERVAL: Duration = Duration::from_millis(500);
const QUEUE_READ_RETRY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub(crate) struct TiledAsset {
    pub(crate) tiles_written: u64,
    pub(crate) dropped_elements: Option<String>,
    pub(crate) source_points: Vec<SourcePoint>,
}

impl TiledAsset {
    fn naming_missing_geoids(self) -> Self {
        let missing = self
            .source_points
            .iter()
            .filter_map(|point| match point.missing_geoid() {
                Ok(reason) => reason.map(|reason| {
                    format!("heights are taken as heights above the ellipsoid: {reason}")
                }),
                Err(error) => Some(format!("no check for a geoid grid could be made: {error}")),
            });
        let notes: Vec<String> = missing.chain(self.dropped_elements).collect();
        Self {
            dropped_elements: (!notes.is_empty()).then(|| notes.join(". ")),
            ..self
        }
    }
}

pub struct JobQueue {
    db: Arc<Database>,
    data_dir: PathBuf,
    pub(crate) storage: Arc<UserStorage>,
    external_tiler_jar: Option<PathBuf>,
    node_odm: Option<NodeOdm>,
    schedule: Arc<JobSchedule>,
    webhooks: Arc<WebhookQueue>,
    build_slots: BuildSlots,
    ids_check: Option<crate::ids_check::IdsCheckSidecar>,
    global_ground: Option<GlobalGround>,
    #[cfg(test)]
    tiler_overlap_probe: Arc<tiler_overlap::Probe>,
}

pub(crate) fn stored_input_path(file_name: &std::ffi::OsStr) -> String {
    format!("input/{}", file_name.to_string_lossy())
}

pub(crate) fn job_with_input_in_asset_dir(job: &JobRecord, asset_dir: &Path) -> JobRecord {
    let mut job_with_input = job.clone();
    // Path::join returns an absolute path unchanged, which is what older job rows hold
    job_with_input.input_path = asset_dir
        .join(&job.input_path)
        .to_string_lossy()
        .into_owned();
    job_with_input
}

fn asset_status_follows_job(asset: &crate::Asset) -> bool {
    !matches!(
        asset.asset_type,
        AssetType::Imagery | AssetType::Czml | AssetType::Kml | AssetType::Geojson
    ) || !matches!(asset.status, crate::AssetStatus::Ready)
}

fn settled_job(
    mut job: JobRecord,
    outcome: Result<TiledAsset, AssetFailure>,
) -> (JobRecord, WebhookEvent) {
    job.completed_at = Some(jiff::Timestamp::now());
    match outcome {
        Ok(tiled) => {
            job.status = JobStatus::Done;
            job.progress = 1.0;
            job.tiles_written = tiled.tiles_written;
            job.error = tiled.dropped_elements;
            (job, WebhookEvent::JobCompleted)
        }
        Err(error) => {
            let is_cancelled = matches!(error, AssetFailure::Cancelled);
            job.error = Some(error.to_string());
            if is_cancelled {
                job.status = JobStatus::Cancelled;
                (job, WebhookEvent::JobCancelled)
            } else {
                job.status = JobStatus::Failed;
                (job, WebhookEvent::JobFailed)
            }
        }
    }
}

fn unrecorded_outcome_error(
    outcome: Result<TiledAsset, AssetFailure>,
    failed_write: &str,
) -> String {
    match outcome {
        Ok(tiled) => format!(
            "the job wrote {} tiles, but {failed_write}",
            tiled.tiles_written
        ),
        Err(error) => format!("{error}, and {failed_write}"),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct InterruptedJobs {
    pub requeued: u64,
    pub failed: u64,
}

pub enum Cancellation {
    Cancelled,
    Stopping,
    AlreadySettled,
}

fn new_job(asset_id: Uuid, input_path: String, output_format: &str) -> JobRecord {
    JobRecord {
        id: Uuid::new_v4(),
        asset_id,
        status: JobStatus::Queued,
        progress: 0.0,
        input_path,
        output_format: output_format.to_string(),
        created_at: jiff::Timestamp::now(),
        started_at: None,
        completed_at: None,
        error: None,
        points_processed: 0,
        tiles_written: 0,
        placement: ModelPlacement::default(),
        mesh_compression: MeshCompression::default(),
        texture_compression: TextureCompression::default(),
        photogrammetry_preset: PhotogrammetryPreset::default(),
    }
}

struct StartedJob {
    job: JobRecord,
    place: JobPlace,
    memory_bytes: u64,
}

fn is_photo_set_job(asset_type: &AssetType, job: &JobRecord) -> bool {
    *asset_type == AssetType::Model && photogrammetry::is_photo_set(Path::new(&job.input_path))
}

impl JobQueue {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Arc<Database>,
        data_dir: PathBuf,
        storage: Arc<UserStorage>,
        external_tiler_jar: Option<PathBuf>,
        node_odm: Option<NodeOdm>,
        webhooks: Arc<WebhookQueue>,
        build_slots: BuildSlots,
        ids_check: Option<crate::ids_check::IdsCheckSidecar>,
        tiling_memory_bytes: u64,
        global_ground: Option<GlobalGround>,
    ) -> Self {
        Self {
            db,
            data_dir,
            storage,
            external_tiler_jar,
            node_odm,
            schedule: JobSchedule::new(tiling_memory_bytes),
            webhooks,
            build_slots,
            ids_check,
            global_ground,
            #[cfg(test)]
            tiler_overlap_probe: Arc::default(),
        }
    }

    pub fn reconstructs_photo_sets(&self) -> bool {
        self.node_odm.is_some()
    }

    pub(crate) fn most_bytes_of_a_job(&self) -> u64 {
        self.schedule.most_bytes_of_a_job()
    }

    pub fn cancel_jobs_of_asset(&self, asset_id: Uuid) {
        self.schedule.cancel_jobs_of_asset(asset_id);
    }

    pub async fn cancel(&self, job_id: Uuid) -> Result<Cancellation, sqlx::Error> {
        if self.schedule.cancel_job(job_id) {
            return Ok(Cancellation::Stopping);
        }
        if let Some(job) = self.db.cancel_queued_job(job_id).await? {
            let status_follows_job = self.status_follows_job(&job).await?;
            self.record_outcome(job, status_follows_job, Err(AssetFailure::Cancelled))
                .await;
            return Ok(Cancellation::Cancelled);
        }
        // the queue can start the job between the two calls above
        if self.schedule.cancel_job(job_id) {
            return Ok(Cancellation::Stopping);
        }
        Ok(Cancellation::AlreadySettled)
    }

    async fn status_follows_job(&self, job: &JobRecord) -> Result<bool, sqlx::Error> {
        Ok(self
            .db
            .get_asset(job.asset_id)
            .await?
            .is_some_and(|asset| asset_status_follows_job(&asset)))
    }

    async fn run_tiler<Tiled: Send + 'static>(
        &self,
        tiler: impl FnOnce() -> Result<Tiled, AssetFailure> + Send + 'static,
    ) -> Result<Tiled, AssetFailure> {
        #[cfg(test)]
        let probe = Arc::clone(&self.tiler_overlap_probe);
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let _counted_tiler = probe.enter();
            tiler()
        })
        .await
        .map_err(|error| error.to_string())?
    }

    async fn write_progress_during<Outcome>(
        &self,
        job_id: Uuid,
        progress: &JobProgress,
        work: impl Future<Output = Outcome>,
    ) -> Outcome {
        tokio::pin!(work);
        let mut written = 0.0;
        loop {
            tokio::select! {
                outcome = &mut work => return outcome,
                () = tokio::time::sleep(PROGRESS_WRITE_INTERVAL) => {}
            }
            let fraction = progress.fraction();
            if fraction == written {
                continue;
            }
            if let Err(error) = self.db.set_running_job_progress(job_id, fraction).await {
                tracing::warn!("Job {job_id}: progress write failed: {error}");
            }
            written = fraction;
        }
    }

    async fn reconstruct(
        &self,
        job: &JobRecord,
        asset_dir: PathBuf,
        place: &JobPlace,
        progress: Arc<JobProgress>,
    ) -> Result<TiledAsset, AssetFailure> {
        let node = self.node_odm.clone().ok_or_else(|| {
            format!(
                "{NODE_ODM_URL_ENV} is not set, so there is no NodeODM to reconstruct the photo set"
            )
        })?;
        // check_photo_set budgets the in-memory photos of for_each_photo with a build slot too
        let photo_transfer_slot = self.build_slots.take().await;

        let job_with_input = job_with_input_in_asset_dir(job, &asset_dir);
        let download_dir = asset_dir.clone();
        let download_cancellation = place.cancellation.clone();
        let download_progress = Arc::clone(&progress);
        tokio::task::spawn_blocking(move || {
            let report_progress = |fraction: f64| {
                // the NodeODM session answers a cancellation between its calls
                let _ = download_progress.report(fraction, &download_cancellation);
            };
            photogrammetry::download_reconstruction(
                &node,
                &job_with_input,
                &download_dir,
                &download_cancellation,
                photo_transfer_slot,
                &report_progress,
            )
        })
        .await
        .map_err(|error| error.to_string())??;

        let memory_bytes = JOB_BUDGET_BYTES.min(self.schedule.most_bytes_of_a_job());
        self.schedule.take_memory(place, memory_bytes).await;
        let job = job.clone();
        let cancellation = place.cancellation.clone();
        self.run_tiler(move || {
            let report = |fraction: f64| progress.report(fraction, &cancellation);
            photogrammetry::tile_reconstruction(
                &job,
                &asset_dir,
                &tiling_dir(&asset_dir),
                &cancellation,
                &TilingProgress::new(&report).part(photogrammetry::RECONSTRUCTED_FRACTION..1.0),
            )
            .map_err(AssetFailure::Server)
        })
        .await
    }

    pub async fn recover_interrupted_jobs(&self) -> Result<InterruptedJobs, sqlx::Error> {
        let mut recovered = InterruptedJobs {
            requeued: 0,
            failed: 0,
        };
        tilings::settle_all(&self.db).await?;
        for QueuedJob { job, starts, .. } in self.db.running_jobs().await? {
            let asset_dir = self.data_dir.join(job.asset_id.to_string());
            if let Err(error) = tiling_output::remove_unfinished_tiles(&asset_dir) {
                tracing::error!("Job {}: {error}", job.id);
            }
            let input_path = job_with_input_in_asset_dir(&job, &asset_dir).input_path;
            let failure = if !Path::new(&input_path).is_file() {
                Some(INPUT_GONE_ERROR.to_string())
            } else if starts >= MOST_STARTS {
                Some(format!(
                    "the server stopped {starts} times during this job, so it is not started again"
                ))
            } else {
                None
            };
            let Some(failure) = failure else {
                self.db.requeue_running_job(job.id).await?;
                recovered.requeued += 1;
                continue;
            };
            let status_follows_job = self.status_follows_job(&job).await?;
            self.record_outcome(job, status_follows_job, Err(AssetFailure::Server(failure)))
                .await;
            recovered.failed += 1;
        }
        tilings::sweep(&self.db, &self.data_dir).await;
        Ok(recovered)
    }

    async fn memory_needed(&self, queued: &QueuedJob, asset_type: AssetType) -> JobMemory {
        let most_bytes = self.schedule.most_bytes_of_a_job();
        let asset_dir = self.data_dir.join(queued.job.asset_id.to_string());
        if queued.job.output_format == IMAGE_PERIOD_FORMAT
            && !image_periods::is_downloaded(&asset_dir)
        {
            return JobMemory::fixed(0);
        }
        // a job that was running when the process ended can be what ended it, by using more than its share
        if queued.starts > 0 {
            return JobMemory::fixed(most_bytes);
        }
        let job = job_with_input_in_asset_dir(&queued.job, &asset_dir);
        let needed = tokio::task::spawn_blocking(move || memory_needed(&asset_type, &job))
            .await
            .unwrap_or(JobMemory::fixed(LEAST_JOB_MEMORY_BYTES));
        let within_limits = |bytes: u64| bytes.max(LEAST_JOB_MEMORY_BYTES).min(most_bytes);
        JobMemory {
            least_bytes: within_limits(needed.least_bytes),
            most_bytes: within_limits(needed.most_bytes),
        }
    }

    async fn next_startable_job(&self) -> Result<Option<StartedJob>, sqlx::Error> {
        let queued = self.db.queued_jobs().await?;
        let mut queue_pass = QueuePass::new(&self.schedule);
        for candidate in self.schedule.next_of_each_owner(queued) {
            let asset_type = self
                .db
                .get_asset(candidate.job.asset_id)
                .await?
                .map(|asset| asset.asset_type);
            let memory = match asset_type {
                Some(asset_type) if is_photo_set_job(&asset_type, &candidate.job) => {
                    JobMemory::fixed(0)
                }
                Some(asset_type) => self.memory_needed(&candidate, asset_type).await,
                None => JobMemory::fixed(0),
            };
            let (place, memory_bytes) = match queue_pass.admit(&candidate, memory) {
                Admission::Started {
                    place,
                    memory_bytes,
                } => (place, memory_bytes),
                Admission::OtherOwnersMayStart | Admission::WaitsForOpSlot => continue,
                Admission::WaitsForMemory => return Ok(None),
            };
            let started = self
                .db
                .start_queued_job(candidate.job.id, jiff::Timestamp::now())
                .await?;
            // none is left to start when the job was cancelled since it was read
            if let Some(job) = started {
                return Ok(Some(StartedJob {
                    job,
                    place,
                    memory_bytes,
                }));
            }
        }
        Ok(None)
    }

    pub async fn start(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut jobs = JoinSet::new();
            loop {
                let queue_was_read = match self.next_startable_job().await {
                    Ok(Some(started)) => {
                        jobs.spawn(Arc::clone(&self).run_job(started));
                        continue;
                    }
                    Ok(None) => true,
                    Err(error) => {
                        tracing::error!("Failed to read the job queue: {error}");
                        false
                    }
                };
                tokio::select! {
                    () = self.schedule.changed.notified() => {}
                    Some(finished) = jobs.join_next() => {
                        if let Err(error) = finished {
                            tracing::error!("A tiling job task ended early: {error}");
                        }
                    }
                    () = tokio::time::sleep(QUEUE_READ_RETRY), if !queue_was_read => {}
                }
            }
        })
    }

    async fn run_job(self: Arc<Self>, started: StartedJob) {
        let StartedJob {
            mut job,
            place,
            memory_bytes,
        } = started;
        let asset_id = job.asset_id;
        // edits check that the asset is ready under this lock before they write its source
        let edits_held_off = crate::edits::lock_asset_writes(asset_id).await;
        let (asset, status_follows_job) = match self.db.get_asset(asset_id).await {
            Ok(Some(mut asset)) => {
                let status_follows_job = asset_status_follows_job(&asset);
                if status_follows_job {
                    asset.status = crate::AssetStatus::Tiling;
                    if let Err(error) = self.db.update_asset(&asset).await {
                        let reason = format!(
                            "writing the tiling status of asset {asset_id} failed: {error}"
                        );
                        self.record_outcome(
                            job,
                            status_follows_job,
                            Err(AssetFailure::Server(reason)),
                        )
                        .await;
                        return;
                    }
                }
                (asset, status_follows_job)
            }
            Ok(None) => {
                self.finish(
                    job,
                    None,
                    Err(AssetFailure::Server(format!("asset {asset_id} is gone"))),
                )
                .await;
                return;
            }
            Err(error) => {
                self.finish(
                    job,
                    None,
                    Err(AssetFailure::Server(format!(
                        "reading asset {asset_id} failed: {error}"
                    ))),
                )
                .await;
                return;
            }
        };
        drop(edits_held_off);

        let asset_dir = self.data_dir.join(asset_id.to_string());
        if let Err(error) = tiling_output::remove_unfinished_tiles(&asset_dir) {
            self.record_outcome(job, status_follows_job, Err(AssetFailure::Server(error)))
                .await;
            return;
        }
        let growth = match AssetGrowth::of(&self.storage, &asset).await {
            Ok(growth) => growth,
            Err(error) => {
                self.record_outcome(job, status_follows_job, Err(error.into()))
                    .await;
                return;
            }
        };
        let asset_type = asset.asset_type;
        let progress = Arc::new(JobProgress::default());
        if job.output_format == IMAGE_PERIOD_FORMAT && !image_periods::is_downloaded(&asset_dir) {
            self.download_images(job, &asset_dir, place, &progress, &growth.claim())
                .await;
            return;
        }
        if job.output_format == IMAGE_PERIOD_FORMAT
            // starting the job set the progress of the download back to 0
            && let Err(error) = self.db.set_running_job_progress(job.id, 1.0).await
        {
            tracing::warn!("Job {}: progress write failed: {error}", job.id);
        }
        let is_cleaned_scan =
            job.output_format == RASTER_OP_FORMAT && asset_type == AssetType::PointCloud;
        let work = async {
            if is_op(&job) {
                let work = self.run_op(&job, &asset_dir, &place, memory_bytes, &progress);
                self.write_progress_during(job.id, &progress, work).await
            } else if is_photo_set_job(&asset_type, &job) {
                let work = self.reconstruct(&job, asset_dir.clone(), &place, Arc::clone(&progress));
                self.write_progress_during(job.id, &progress, work).await
            } else {
                match self
                    .convert_input(&mut job, &asset_dir, &place, memory_bytes)
                    .await
                {
                    Ok(left_out) => {
                        let work =
                            self.tile_asset(&job, asset_type, &place, memory_bytes, &progress);
                        let tiled = self.write_progress_during(job.id, &progress, work).await;
                        tiled.map(|tiled| TiledAsset {
                            dropped_elements: join_dropped(
                                &left_out
                                    .into_iter()
                                    .chain(tiled.dropped_elements)
                                    .collect::<Vec<_>>(),
                            ),
                            ..tiled
                        })
                    }
                    Err(failure) => Err(failure),
                }
            }
        };
        let outcome = self.within_storage(&growth, &place, work).await;
        let job_id = job.id;
        let outcome = match outcome {
            Ok(_) if is_cleaned_scan && !place.cancellation.is_cancelled() => {
                match self.store_cleaned_scan(job_id, &asset_dir).await {
                    Ok(()) => {
                        self.leave_queued(&job, place).await;
                        return;
                    }
                    Err(reason) => Err(AssetFailure::Server(reason)),
                }
            }
            outcome => outcome,
        };
        let is_cancelled = place.cancellation.is_cancelled()
            && !matches!(outcome, Err(AssetFailure::StorageFull(_)));
        let outcome = self
            .settled_tiles(
                &job,
                asset_dir,
                outcome.map(TiledAsset::naming_missing_geoids),
                is_cancelled,
            )
            .await;
        let gave_way =
            matches!(outcome, Err(AssetFailure::Cancelled)) && !place.cancellation.is_cancelled();
        let outcome = if gave_way {
            match self.queue_again(&job, place).await {
                Ok(()) => return,
                Err(error) => Err(AssetFailure::Server(format!(
                    "queueing the stopped raster op again failed: {error}"
                ))),
            }
        } else {
            outcome
        };
        self.record_outcome(job, status_follows_job, outcome).await;
        if let Err(error) = tilings::settle(&self.db, job_id).await {
            tracing::error!("Job {job_id}: settling its tiling failed: {error}");
        }
        tilings::sweep(&self.db, &self.data_dir).await;
    }

    async fn within_storage(
        &self,
        growth: &AssetGrowth,
        place: &JobPlace,
        work: impl Future<Output = Result<TiledAsset, AssetFailure>>,
    ) -> Result<TiledAsset, AssetFailure> {
        tokio::pin!(work);
        let full = tokio::select! {
            outcome = &mut work => {
                let tiled = outcome?;
                growth.make_room().await?;
                return Ok(tiled);
            }
            full = growth.outgrown() => full,
        };
        place.cancellation.cancel();
        // the job's files are deleted next, and the work writes them until it has ended
        let _ = work.await;
        Err(full.into())
    }

    async fn queue_again(&self, job: &JobRecord, place: JobPlace) -> Result<(), sqlx::Error> {
        self.db.requeue_job_that_gave_way(job.id).await?;
        tracing::info!(
            "Job {} gave way to another user's job and is queued again",
            job.id
        );
        self.leave_queued(job, place).await;
        Ok(())
    }

    async fn store_cleaned_scan(&self, job_id: Uuid, asset_dir: &Path) -> Result<(), String> {
        let (output_dir, asset_dir) = (tiling_dir(asset_dir), asset_dir.to_path_buf());
        let input_path =
            tokio::task::spawn_blocking(move || keep_cleaned_scan(&output_dir, &asset_dir))
                .await
                .map_err(|error| error.to_string())??;
        self.db
            .requeue_op_as_tiling(job_id, &input_path)
            .await
            .map_err(|error| format!("queueing the tiling of the cleaned scan failed: {error}"))
    }

    async fn leave_queued(&self, job: &JobRecord, place: JobPlace) {
        let job_id = job.id;
        let files = MeasuredFiles::Asset(job.asset_id);
        measure(&self.db, &self.data_dir, files).await;
        let cancellation = place.cancellation.clone();
        drop(place);
        if cancellation.is_cancelled()
            && let Err(error) = self.cancel(job_id).await
        {
            tracing::error!("Job {job_id}: cancelling it failed: {error}");
        }
    }

    async fn download_images(
        &self,
        job: JobRecord,
        asset_dir: &Path,
        place: JobPlace,
        progress: &JobProgress,
        claim: &StorageClaim,
    ) {
        let request = asset_dir.join(&job.input_path);
        let work = image_periods::download(
            &self.data_dir,
            asset_dir,
            &request,
            progress,
            &place.cancellation,
            claim,
        );
        let downloaded = self.write_progress_during(job.id, progress, work).await;
        let failure = match downloaded {
            Ok(()) if !place.cancellation.is_cancelled() => {
                match self.db.requeue_downloaded_job(job.id).await {
                    // the place is given back first, or the queue finds the asset busy
                    Ok(()) => {
                        self.leave_queued(&job, place).await;
                        return;
                    }
                    Err(error) => {
                        AssetFailure::Server(format!("queueing the job again failed: {error}"))
                    }
                }
            }
            Ok(()) => AssetFailure::Cancelled,
            Err(failure) => failure,
        };
        self.record_outcome(job, true, Err(failure)).await;
    }

    async fn run_op(
        &self,
        job: &JobRecord,
        asset_dir: &Path,
        place: &JobPlace,
        memory_bytes: u64,
        progress: &JobProgress,
    ) -> Result<TiledAsset, AssetFailure> {
        let output_dir = tiling_dir(asset_dir);
        raster_ops::run_job(OpRun {
            data_dir: &self.data_dir,
            request_file: &asset_dir.join(&job.input_path),
            output_dir: &output_dir,
            memory_bytes,
            cancellation: &place.cancellation,
            stop: &place.stop,
            progress,
        })
        .await?;
        let result_bytes = files_below(&output_dir)?
            .iter()
            .map(|file| file.bytes)
            .sum();
        self.db
            .set_asset_size(job.asset_id, result_bytes)
            .await
            .map_err(|error| format!("writing the size of the result failed: {error}"))?;
        Ok(TiledAsset {
            tiles_written: 0,
            dropped_elements: None,
            source_points: Vec::new(),
        })
    }

    async fn settled_tiles(
        &self,
        job: &JobRecord,
        asset_dir: PathBuf,
        outcome: Result<TiledAsset, AssetFailure>,
        is_cancelled: bool,
    ) -> Result<TiledAsset, AssetFailure> {
        let published = match outcome {
            Ok(_) if is_cancelled => Err(AssetFailure::Cancelled),
            Ok(tiled) => self
                .publish(job, &asset_dir)
                .await
                .map(|()| tiled)
                .map_err(AssetFailure::Server),
            Err(failure) => Err(failure),
        };
        let Err(failure) = published else {
            return published;
        };
        tokio::task::spawn_blocking(move || {
            tiling_output::remove_unfinished_tiles(&asset_dir)?;
            if is_cancelled {
                return Err(AssetFailure::Cancelled);
            }
            element_store::remove_store(&asset_dir)?;
            Err(failure)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    async fn publish(&self, job: &JobRecord, asset_dir: &Path) -> Result<(), String> {
        let staged = tiling_dir(asset_dir);
        let built = staged.clone();
        tokio::task::spawn_blocking(move || element_store::finish_build(&built, true))
            .await
            .map_err(|error| error.to_string())??;
        if staged.join(TILESET_FILE).exists() || staged.join(LAYER_JSON).exists() {
            return tilings::put_in_place(&self.db, &self.data_dir, staged, job.asset_id, job.id)
                .await;
        }
        let asset_dir = asset_dir.to_path_buf();
        tokio::task::spawn_blocking(move || tiling_output::publish_layer(&asset_dir))
            .await
            .map_err(|error| error.to_string())?
    }

    async fn has_finished_tiles(&self, asset_id: Uuid) -> Result<bool, sqlx::Error> {
        let tiling = tilings::live_tiling(&self.db, &self.data_dir, asset_id).await?;
        Ok(tiling.is_some() || has_finished_layer(&self.data_dir, asset_id))
    }

    async fn convert_input(
        &self,
        job: &mut JobRecord,
        asset_dir: &Path,
        place: &JobPlace,
        memory_bytes: u64,
    ) -> Result<Vec<String>, AssetFailure> {
        let source = asset_dir.join(&job.input_path);
        let Some(converted_from) = ConvertedFrom::of_extension(&lowercase_extension(&source))
        else {
            return Ok(Vec::new());
        };
        let ifc_path = source.with_extension("ifc");
        let left_out = match converted_from {
            ConvertedFrom::Revit | ConvertedFrom::Dgn => {
                let (source, cancellation) = (source.clone(), place.cancellation.clone());
                let crs = job.placement.crs.clone();
                self.run_tiler(move || {
                    // rvt and dgn-read read nested records on the calling thread, and a stack overflow aborts the server
                    let pool = ifc_lite_processing::geometry_pool_builder()
                        .num_threads(1)
                        .build()
                        .map_err(|error| {
                            format!("could not start the conversion thread: {error}")
                        })?;
                    pool.install(|| match converted_from {
                        ConvertedFrom::Dgn => {
                            dgn::write_ifc(&source, &ifc_path, crs.as_deref(), &cancellation)
                        }
                        _ => revit::write_ifc(&source, &ifc_path, &cancellation),
                    })
                })
                .await?
            }
            ConvertedFrom::Navisworks => {
                navisworks::write_ifc(
                    asset_dir,
                    &source,
                    &ifc_path,
                    job.placement.units.as_deref(),
                    memory_bytes,
                    &place.cancellation,
                )
                .await?
            }
        };
        job.input_path = Path::new(&job.input_path)
            .with_extension("ifc")
            .to_string_lossy()
            .into_owned();
        self.db
            .record_conversion(job, converted_from)
            .await
            .map_err(|error| format!("recording the conversion of the file failed: {error}"))?;
        tokio::fs::remove_file(&source)
            .await
            .map_err(|error| format!("removing {} failed: {error}", source.display()))?;
        Ok(left_out)
    }

    async fn tile_asset(
        &self,
        job: &JobRecord,
        asset_type: AssetType,
        place: &JobPlace,
        memory_bytes: u64,
        progress: &Arc<JobProgress>,
    ) -> Result<TiledAsset, AssetFailure> {
        let asset_dir = self.data_dir.join(job.asset_id.to_string());
        let tiling_job = job_with_input_in_asset_dir(job, &asset_dir);
        let jar = self.external_tiler_jar.clone();
        let terrain = TerrainAccess::of(
            &self.db,
            &self.data_dir,
            self.global_ground.clone(),
            &job.placement.source_options,
        )
        .await?;
        let cancellation = place.cancellation.clone();
        let progress = Arc::clone(progress);
        self.run_tiler(move || {
            let runtime = tokio::runtime::Handle::current();
            // rayon threads that wait in one job run whole tasks of another, so jobs share no pool
            // ifc-lite-geometry recurses on nested solids and placements, and a stack overflow aborts the server
            let pool = ifc_lite_processing::geometry_pool_builder()
                .build()
                .map_err(|error| format!("could not start the tiling threads: {error}"))?;
            pool.install(|| {
                let _runtime_context = runtime.enter();
                let report = |fraction: f64| progress.report(fraction, &cancellation);
                tile(
                    &asset_type,
                    &tiling_job,
                    &TilingRun {
                        output_dir: &tiling_dir(&asset_dir),
                        external_tiler_jar: jar.as_deref(),
                        memory_bytes,
                        terrain: &terrain,
                        progress: TilingProgress::new(&report),
                    },
                )
            })
        })
        .await
    }

    async fn record_outcome(
        &self,
        job: JobRecord,
        status_follows_job: bool,
        outcome: Result<TiledAsset, AssetFailure>,
    ) {
        let asset_id = job.asset_id;
        let asset = match self.db.get_asset(asset_id).await {
            Ok(asset) => asset,
            Err(error) => {
                let read_failure = format!("reading asset {asset_id} failed: {error}");
                let reason = unrecorded_outcome_error(outcome, &read_failure);
                self.finish(job, None, Err(AssetFailure::Server(reason)))
                    .await;
                return;
            }
        };
        let Some(mut asset) = asset else {
            // tilers still writing when the delete route removed this directory recreate it
            let asset_dir = self.data_dir.join(asset_id.to_string());
            if let Err(error) = remove_dir_if_present(&asset_dir).await {
                tracing::error!("Job {}: {error}", job.id);
            }
            self.finish(
                job,
                None,
                Err(AssetFailure::Server(DELETED_ASSET_ERROR.to_string())),
            )
            .await;
            return;
        };

        if status_follows_job && matches!(outcome, Err(AssetFailure::Cancelled)) {
            let keeps_tiles = match self.has_finished_tiles(asset_id).await {
                Ok(keeps_tiles) => keeps_tiles,
                Err(error) => {
                    let reason = format!("reading the tiling of asset {asset_id} failed: {error}");
                    self.finish(job, None, Err(AssetFailure::Server(reason)))
                        .await;
                    return;
                }
            };
            if keeps_tiles {
                asset.status = crate::AssetStatus::Ready;
                self.finish(job, Some(asset), Err(AssetFailure::Cancelled))
                    .await;
                return;
            }
        }

        // a client polling the job stops at Done and reads the asset straight after
        let outcome = match outcome {
            Ok(tiled) if status_follows_job => {
                match self
                    .db
                    .record_tiled_asset(asset_id, job.id, tiled.tiles_written)
                    .await
                {
                    Ok(()) => Ok(tiled),
                    Err(write_error) => {
                        let failed_write =
                            format!("writing the status of asset {asset_id} failed: {write_error}");
                        Err(AssetFailure::Server(unrecorded_outcome_error(
                            Ok(tiled),
                            &failed_write,
                        )))
                    }
                }
            }
            outcome => outcome,
        };
        if status_follows_job && let Err(failure) = &outcome {
            asset.status = failure.asset_status();
            self.finish(job, Some(asset), outcome).await;
            return;
        }
        if outcome.is_ok() && status_follows_job {
            // apply_retention removes older version directories
            crate::ids_check::check_ready_asset(
                &self.db,
                &self.data_dir,
                self.ids_check.clone(),
                asset_id,
            )
            .await;
        }
        if outcome.is_ok() {
            // tiles from the edited IFC already hold every edit
            let edits = self
                .data_dir
                .join(asset_id.to_string())
                .join(crate::edits::EDITS_FILE);
            if let Err(reason) = element_store::remove_file_if_present(&edits) {
                tracing::error!("Job {}: {reason}", job.id);
            }
        }
        if outcome.is_ok()
            && let Err(reason) = crate::model_versions::apply_retention(
                &self.db,
                &self.data_dir,
                &self.webhooks,
                asset_id,
            )
            .await
        {
            tracing::error!("Job {}: {reason}", job.id);
        }
        self.finish(job, None, outcome).await;
    }

    async fn write_end(
        &self,
        settled: &JobRecord,
        asset: Option<&crate::Asset>,
    ) -> Result<(), sqlx::Error> {
        match asset {
            Some(asset) => self.db.update_asset_and_job(asset, settled).await,
            None => self.db.update_job(settled).await,
        }
    }

    async fn finish(
        &self,
        job: JobRecord,
        mut asset: Option<crate::Asset>,
        outcome: Result<TiledAsset, AssetFailure>,
    ) {
        if job.output_format == IMAGE_PERIOD_FORMAT {
            let asset_dir = self.data_dir.join(job.asset_id.to_string());
            image_periods::remove_downloads(&asset_dir).await;
        }
        if job.output_format == BUILDINGS_FORMAT {
            let asset_dir = self.data_dir.join(job.asset_id.to_string());
            building_jobs::remove_parts(&asset_dir).await;
        }
        let files = MeasuredFiles::Asset(job.asset_id);
        measure(&self.db, &self.data_dir, files).await;
        let (mut settled, mut event) = settled_job(job.clone(), outcome.clone());
        if let Err(write_error) = self.write_end(&settled, asset.as_ref()).await {
            tracing::error!("Job {}: writing its outcome failed: {write_error}", job.id);
            let failed_write = format!("writing the job's outcome failed: {write_error}");
            let reason = unrecorded_outcome_error(outcome, &failed_write);
            (settled, event) = settled_job(job, Err(AssetFailure::Server(reason)));
            if let Some(asset) = &mut asset {
                asset.status = crate::AssetStatus::Error;
            }
            if let Err(write_error) = self.write_end(&settled, asset.as_ref()).await {
                tracing::error!(
                    "Job {}: it reads as running until the next restart, writing its failure failed too: {write_error}",
                    settled.id
                );
                return;
            }
        }

        match (&settled.status, &settled.error) {
            (JobStatus::Failed, Some(error)) => {
                tracing::error!("Job {} failed: {error}", settled.id)
            }
            (JobStatus::Cancelled, _) => tracing::info!("Job {} was cancelled", settled.id),
            _ => tracing::info!(
                "Job {} completed: {} tiles",
                settled.id,
                settled.tiles_written
            ),
        }
        let asset_owner_id = match self.db.get_asset(settled.asset_id).await {
            Ok(asset) => asset.and_then(|asset| asset.owner_id),
            Err(error) => {
                tracing::error!(
                    "Job {}: reading its asset's owner failed: {error}",
                    settled.id
                );
                None
            }
        };
        self.webhooks
            .emit(
                event,
                asset_owner_id.as_deref(),
                serde_json::json!({
                    "job_id": settled.id,
                    "asset_id": settled.asset_id,
                    "completed_at": settled.completed_at.map(crate::rfc3339::format_zulu),
                    "tiles_written": settled.tiles_written,
                    "error": settled.error,
                }),
            )
            .await;
    }

    /// Submit a new job.
    pub async fn submit(
        &self,
        asset_id: Uuid,
        input_path: String,
        placement: ModelPlacement,
        mesh_compression: MeshCompression,
        texture_compression: TextureCompression,
        photogrammetry_preset: PhotogrammetryPreset,
    ) -> Result<JobRecord, sqlx::Error> {
        let output_format = match self.db.get_asset(asset_id).await? {
            Some(asset) if asset.asset_type == AssetType::Terrain => "quantized-mesh",
            _ => "3dtiles",
        };
        self.queue_job(JobRecord {
            placement,
            mesh_compression,
            texture_compression,
            photogrammetry_preset,
            ..new_job(asset_id, input_path, output_format)
        })
        .await
    }

    pub(crate) async fn submit_op(
        &self,
        asset_id: Uuid,
        request_path: String,
        job_format: &str,
        placement: ModelPlacement,
    ) -> Result<JobRecord, sqlx::Error> {
        self.queue_job(JobRecord {
            placement,
            ..new_job(asset_id, request_path, job_format)
        })
        .await
    }

    async fn queue_job(&self, job: JobRecord) -> Result<JobRecord, sqlx::Error> {
        self.db.create_job(&job).await?;
        self.schedule.changed.notify_one();
        Ok(job)
    }

    /// Get job status.
    pub async fn get_status(&self, job_id: Uuid) -> Result<Option<JobRecord>, sqlx::Error> {
        self.db.get_job(job_id).await
    }
}

const LEAST_JOB_MEMORY_BYTES: u64 = 32 * 1024 * 1024;
// a geometry read peaks near ten times the IFC size
const MODEL_PEAK_PER_SOURCE_BYTE: u64 = 10;
const VECTOR_PEAK_PER_SOURCE_BYTE: u64 = 20;

fn stored_bytes(files: &[PathBuf]) -> u64 {
    files
        .iter()
        .filter_map(|path| path.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

fn is_tiled_out_of_core(job: &JobRecord, model_files: &[PathBuf]) -> bool {
    matches!(
        tiler_of_input(Path::new(&job.input_path)),
        Ok(Tiler::RealityCapture)
    ) || passes_the_job_budget(model_files).unwrap_or(false)
}

pub(crate) fn is_op(job: &JobRecord) -> bool {
    [
        RASTER_OP_FORMAT,
        IMAGE_PERIOD_FORMAT,
        SCENE_FORMAT,
        BUILDINGS_FORMAT,
    ]
    .contains(&job.output_format.as_str())
}

// 0 for a file the tiler is about to refuse
fn memory_needed(asset_type: &AssetType, job: &JobRecord) -> JobMemory {
    if is_op(job) {
        let bytes = raster_ops::memory_needed(Path::new(&job.input_path));
        return JobMemory::fixed(bytes.unwrap_or(0));
    }
    let Ok(files) = main_files(Path::new(&job.input_path)) else {
        return JobMemory::fixed(0);
    };
    let bytes = match asset_type {
        AssetType::PointCloud => {
            if let [file] = files.as_slice()
                && splat_reader::is_splat_capture(file).unwrap_or(false)
            {
                return JobMemory::fixed(splat_reader::bytes_held_by_tiling(file));
            }
            tiletopia_ingest::bytes_held_by_point_cloud_tiling(&files).unwrap_or(0)
        }
        AssetType::Terrain => {
            terrain_mosaic::merged_dem_bytes(&files, &job.placement.source_options)
                .unwrap_or(0)
                .max(raster_files::most_bytes_held(&files))
        }
        AssetType::Vector => JOB_BUDGET_BYTES
            .max(stored_bytes(&files).saturating_mul(VECTOR_PEAK_PER_SOURCE_BYTE))
            .max(vector_files::bytes_held(&files).unwrap_or(0)),
        AssetType::Model if files.iter().all(|path| tiletopia_capture::takes(path)) => {
            // a file read into memory fits the budget, and a larger one goes to the out-of-core tiler
            if is_tiled_out_of_core(job, &files) {
                let cores = std::thread::available_parallelism().map_or(1, |count| count.get());
                let held_by = |count: usize| {
                    let workers = CaptureWorkers {
                        count,
                        ktx2_atlas_side: Ktx2AtlasSide::Texels2048,
                    };
                    workers
                        .bytes_held(job.texture_compression)
                        .max(JOB_BUDGET_BYTES)
                };
                return JobMemory {
                    least_bytes: held_by(1),
                    most_bytes: held_by(cores),
                };
            }
            JOB_BUDGET_BYTES
        }
        AssetType::Model => {
            let extension = lowercase_extension(Path::new(&job.input_path));
            let peak_per_source_byte = match ConvertedFrom::of_extension(&extension) {
                Some(ConvertedFrom::Revit) => revit::REVIT_PEAK_PER_SOURCE_BYTE,
                Some(ConvertedFrom::Navisworks) => navisworks::NAVISWORKS_PEAK_PER_SOURCE_BYTE,
                Some(ConvertedFrom::Dgn) => dgn::DGN_PEAK_PER_SOURCE_BYTE,
                None => MODEL_PEAK_PER_SOURCE_BYTE,
            };
            JOB_BUDGET_BYTES.max(stored_bytes(&files).saturating_mul(peak_per_source_byte))
        }
        AssetType::Imagery | AssetType::Voxels => JOB_BUDGET_BYTES,
        AssetType::Czml | AssetType::Kml | AssetType::Geojson => 0,
    };
    JobMemory::fixed(bytes)
}

struct TilingRun<'a> {
    output_dir: &'a Path,
    external_tiler_jar: Option<&'a Path>,
    memory_bytes: u64,
    terrain: &'a TerrainAccess,
    progress: TilingProgress<'a>,
}

/// Tile one asset and report how many tiles it wrote. Blocking.
fn tile(
    asset_type: &AssetType,
    job: &JobRecord,
    run: &TilingRun<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let input_path = Path::new(&job.input_path);
    let placement = &job.placement;
    let tiles_written = match asset_type {
        AssetType::PointCloud => {
            let compression = PointCompression::try_from(job.mesh_compression)
                .map_err(|reason| AssetFailure::UploadedData(reason.into()))?;
            return tile_point_cloud_upload(input_path, placement, compression, run);
        }
        AssetType::Model | AssetType::Vector => {
            match tiler_of_input(input_path).map_err(AssetFailure::UploadedData)? {
                Tiler::Native { source_is_z_up } => {
                    let extension = lowercase_extension(input_path);
                    return tile_native(job, &extension, source_is_z_up, run);
                }
                Tiler::Vector => {
                    return vector_files::tile(
                        &main_files(input_path)?,
                        run.output_dir,
                        placement,
                        run.terrain,
                        run.external_tiler_jar,
                        run.memory_bytes,
                        &run.progress,
                    );
                }
                Tiler::RealityCapture => {
                    let model_files = main_files(input_path)?;
                    // ion takes an OBJ capture as z up
                    let up_axis = UpAxis::Z;
                    return reality_capture::tile_job(
                        job,
                        &model_files,
                        up_axis,
                        run.output_dir,
                        run.memory_bytes,
                        &run.progress,
                    );
                }
            }
        }
        AssetType::Terrain => {
            let crs = placement.crs.as_deref();
            let converted_dir = run.output_dir.join("converted-dems");
            let dems = raster_files::readable_dems(
                main_files(input_path)?,
                &converted_dir,
                run.memory_bytes,
            )?;
            let has_plain_heights = placement.source_options == SourceOptions::default();
            let tiles_written = match dems.as_slice() {
                [dem] if has_plain_heights => terrain_bundle::write_dem_bundle(
                    dem,
                    run.output_dir,
                    crs,
                    run.memory_bytes,
                    run.terrain.global_ground.as_ref(),
                    &run.progress,
                )?,
                dems => terrain_mosaic::write_merged_dem_bundle(
                    dems,
                    run.output_dir,
                    crs,
                    run.memory_bytes,
                    &DemMeaning::of(&placement.source_options, run.terrain)?,
                    &run.progress,
                )?,
            };
            if converted_dir.exists() {
                std::fs::remove_dir_all(&converted_dir)
                    .map_err(|e| format!("could not remove {}: {e}", converted_dir.display()))?;
            }
            tiles_written
        }
        AssetType::Imagery if lowercase_extension(input_path) == MERGED_FILES_EXTENSION => {
            imagery::merge_rasters(&main_files(input_path)?, run.output_dir, &run.progress)?;
            0
        }
        AssetType::Imagery => {
            return Err(AssetFailure::Server(
                "imagery assets are not tiled".to_string(),
            ));
        }
        AssetType::Voxels => {
            crate::voxels::tile(input_path, run.output_dir, placement, &run.progress)?
        }
        AssetType::Czml | AssetType::Kml | AssetType::Geojson => {
            return Err(AssetFailure::Server(
                "CZML, KML and GeoJSON assets are served as uploaded, not tiled".to_string(),
            ));
        }
    };
    Ok(TiledAsset {
        tiles_written,
        dropped_elements: None,
        source_points: Vec::new(),
    })
}

fn tile_point_cloud_upload(
    input_path: &Path,
    placement: &ModelPlacement,
    compression: PointCompression,
    run: &TilingRun<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let is_merged = lowercase_extension(input_path) == MERGED_FILES_EXTENSION;
    if is_merged || !splat_reader::is_splat_capture(input_path)? {
        return tile_point_cloud(&main_files(input_path)?, placement, compression, run);
    }
    let tiles = splat_reader::tile(
        input_path,
        placement.position().as_ref(),
        MAXIMUM_SPLATS_PER_JOB,
        run.output_dir,
        &run.progress,
    )?;
    Ok(TiledAsset {
        tiles_written: tiles as u64,
        dropped_elements: None,
        source_points: Vec::new(),
    })
}

pub(crate) fn point_cloud_upload_reference(
    placement: &ModelPlacement,
) -> Result<UploadReference, String> {
    let system = match (&placement.crs, placement.position()) {
        (Some(crs), _) => Some(
            parse_crs_definition(crs)
                .map_err(|reason| format!("crs {reason}"))?
                .into(),
        ),
        (None, position) => position.map(DetectedCrs::EastNorthUp),
    };
    Ok(UploadReference {
        crs: system.map(|system| UploadCrs {
            system,
            overrides_the_files: placement.source_options.crs_overrides_the_files,
        }),
        heights: placement.source_options.height_reference,
    })
}

fn tile_point_cloud(
    input_files: &[PathBuf],
    placement: &ModelPlacement,
    compression: PointCompression,
    run: &TilingRun<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let upload = point_cloud_upload_reference(placement).map_err(AssetFailure::UploadedData)?;
    let mut scan = tiletopia_ingest::read_merged_point_cloud(
        input_files,
        &upload,
        run.memory_bytes,
        &run.progress.part(0.0..0.6),
    )?;
    let source_points = std::mem::take(&mut scan.source_points);
    let tiles = tiletopia_core::point_cloud_tiler::tile_point_cloud(
        scan,
        run.output_dir,
        compression,
        &run.progress.part(0.6..1.0),
    )?;
    Ok(TiledAsset {
        tiles_written: tiles as u64,
        dropped_elements: None,
        source_points,
    })
}

#[derive(Debug, PartialEq)]
pub(crate) enum Tiler {
    /// This repository's own readers and mesh tiler. `source_is_z_up` says the
    /// format's own coordinates are z-up, so the written glTF gets rotated.
    Native {
        source_is_z_up: bool,
    },
    Vector,
    RealityCapture,
}

/// Which tiler takes this file extension. Mesh formats are all native, and so
/// is an IFC.
pub(crate) fn tiler_for(extension: &str) -> Result<Tiler, String> {
    let mesh = |source_is_z_up| Ok(Tiler::Native { source_is_z_up });
    match extension {
        "ifc" | "ifczip" => mesh(true),
        extension if ConvertedFrom::of_extension(extension).is_some() => mesh(true),
        "gltf" | "glb" => mesh(false),
        "obj" => mesh(false),
        // the reader turns the file's GlobalSettings UpAxis into y up itself
        "fbx" => mesh(false),
        // dae_reader converts the file's up_axis to y up
        "dae" => mesh(false),
        // autocad world coordinates are z up
        "dxf" | "dwg" => mesh(true),
        "gml" => mesh(true),
        extension if is_landxml(extension) => mesh(true),
        "geojson" | "json" | "topojson" | "gpkg" | "kml" | "kmz" | "shp" | "gdb" => {
            Ok(Tiler::Vector)
        }
        other => Err(format!(
            "{other}: neither the native tiler nor the external one takes this format"
        )),
    }
}

pub(crate) fn tiler_of_input(input_path: &Path) -> Result<Tiler, String> {
    if lowercase_extension(input_path) == reality_capture::CAPTURE_EXTENSION {
        return Ok(Tiler::RealityCapture);
    }
    let files = main_files(input_path).map_err(|error| error.to_string())?;
    let first = files.first().ok_or("no file to tile")?;
    match tiler_for(&lowercase_extension(first))? {
        // read_model turns every merged model z up
        Tiler::Native { .. } if lowercase_extension(input_path) == MERGED_FILES_EXTENSION => {
            Ok(Tiler::Native {
                source_is_z_up: true,
            })
        }
        tiler => Ok(tiler),
    }
}

pub(crate) fn map_conversion_of_unplaced_upload(
    placement: &ModelPlacement,
    ifc_source: &[u8],
) -> Result<Option<MapConversionPlacement>, IngestError> {
    if placement.position().is_some() {
        return Ok(None);
    }
    let crs = upload_crs(placement)?;
    tiletopia_ingest::ifc_reader::map_conversion_placement(ifc_source, crs.as_ref())
}

pub(crate) fn upload_crs(placement: &ModelPlacement) -> Result<Option<CrsDef>, IngestError> {
    placement
        .crs
        .as_deref()
        .map(|crs| {
            parse_crs_definition(crs)
                .map_err(|reason| IngestError::ParseError(format!("crs {reason}")))
        })
        .transpose()
}

pub(crate) fn east_north_up_placement(
    placement: &ModelPlacement,
    ifc_source: &[u8],
    first_batch: &IfcMeshBatch,
) -> Result<Option<MapConversionPlacement>, IngestError> {
    let Some(map_conversion) = map_conversion_of_unplaced_upload(placement, ifc_source)? else {
        return Ok(None);
    };
    if map_conversion.flat_frame_places(first_batch)? {
        return Ok(None);
    }
    Ok(Some(map_conversion))
}

pub(crate) const MERGED_FILES_LIST: &str = "files.merged";
const MERGED_FILES_EXTENSION: &str = "merged";

pub(crate) fn list_main_files(
    directory: &Path,
    list_file: &str,
    main_files: &[&Path],
) -> Result<(), AssetFailure> {
    let names: Vec<String> = main_files
        .iter()
        .map(|path| slash_separated(path))
        .collect();
    // create_new refuses an uploaded file of the same name
    std::fs::File::create_new(directory.join(list_file))
        .and_then(|file| Ok(serde_json::to_writer(file, &names)?))
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => {
                AssetFailure::UploadedData(format!("{list_file}: {error}"))
            }
            _ => AssetFailure::Server(format!("{list_file}: {error}")),
        })
}

pub(crate) fn main_files(input_path: &Path) -> Result<Vec<PathBuf>, IngestError> {
    let extension = lowercase_extension(input_path);
    let is_list =
        extension == MERGED_FILES_EXTENSION || extension == reality_capture::CAPTURE_EXTENSION;
    if !is_list {
        return Ok(vec![input_path.to_path_buf()]);
    }
    let names: Vec<String> = serde_json::from_slice(&std::fs::read(input_path)?)
        .map_err(|error| IngestError::ParseError(format!("{}: {error}", input_path.display())))?;
    Ok(names
        .iter()
        .map(|name| input_path.with_file_name(name))
        .collect())
}

pub(crate) fn turn_z_up(meshes: &mut [tiletopia_ingest::MeshData], source_is_z_up: bool) {
    for mesh in meshes {
        for position in &mut mesh.positions {
            *position = crate::dxf_export::z_up(*position, source_is_z_up);
        }
        for normal in &mut mesh.normals {
            *normal = crate::dxf_export::z_up(*normal, source_is_z_up);
        }
    }
}

pub(crate) struct ModelRead {
    pub(crate) meshes: Vec<tiletopia_ingest::MeshData>,
    lost_geometry: Option<String>,
}

fn read_model_file(
    path: &Path,
    upload_unit: Option<&str>,
    drawing_crs: Option<&CrsDef>,
    max_bytes_held: u64,
) -> Result<ModelRead, IngestError> {
    if tiletopia_capture::takes(path) {
        let bytes =
            tiletopia_capture::bytes_read_into_memory(path).map_err(|error| match error {
                CaptureError::Io(error) => IngestError::Io(error),
                CaptureError::Input(reason) => IngestError::ParseError(reason),
            })?;
        if bytes > max_bytes_held {
            return Err(IngestError::TooLarge(format!(
                "reading it takes about {bytes} bytes, past the {max_bytes_held} byte limit"
            )));
        }
    }
    if !tiletopia_ingest::dxf_reader::is_drawing(&lowercase_extension(path)) {
        return Ok(ModelRead {
            meshes: tiletopia_ingest::read_mesh(path, max_bytes_held)?,
            lost_geometry: None,
        });
    }
    let upload_unit = upload_unit
        .map(tiletopia_ingest::dxf_reader::DrawingUnit::named)
        .transpose()?;
    let mut drawing =
        tiletopia_ingest::dxf_reader::read_elements(path, max_bytes_held, upload_unit)?;
    if let Some(crs) = drawing_crs
        && !crs.is_geocentric()?
    {
        convert_metres_to_units_of(&mut drawing.meshes, crs)?;
    }
    Ok(ModelRead {
        meshes: drawing.meshes,
        lost_geometry: drawing.lost_geometry,
    })
}

fn passes_the_job_budget(model_files: &[PathBuf]) -> Result<bool, AssetFailure> {
    if !model_files
        .iter()
        .all(|path| tiletopia_capture::takes(path))
    {
        return Ok(false);
    }
    let mut bytes = 0;
    for path in model_files {
        bytes += tiletopia_capture::bytes_read_into_memory(path)?;
    }
    Ok(bytes > JOB_BUDGET_BYTES)
}

pub(crate) fn read_model(
    job: &JobRecord,
    drawing_crs: Option<&CrsDef>,
    max_bytes_held: u64,
) -> Result<ModelRead, IngestError> {
    let input_path = Path::new(&job.input_path);
    let upload_unit = job.placement.units.as_deref();
    if lowercase_extension(input_path) != MERGED_FILES_EXTENSION {
        return read_model_file(input_path, upload_unit, drawing_crs, max_bytes_held);
    }

    let model_files = main_files(input_path)?;
    let list_dir = input_path.parent().unwrap_or(input_path);
    let mut merged = Vec::new();
    let mut lost_geometry = Vec::new();
    let mut bytes_held = 0;
    for path in &model_files {
        let model_file = slash_separated(path.strip_prefix(list_dir).unwrap_or(path));
        let Ok(Tiler::Native { source_is_z_up }) = tiler_for(&lowercase_extension(path)) else {
            return Err(IngestError::UnsupportedFormat(model_file));
        };
        let read = read_model_file(path, upload_unit, drawing_crs, max_bytes_held - bytes_held)
            .map_err(|error| match error {
                IngestError::TooLarge(reason) => {
                    IngestError::TooLarge(format!("{model_file}: {reason}"))
                }
                IngestError::Io(error) => IngestError::Io(std::io::Error::new(
                    error.kind(),
                    format!("{model_file}: {error}"),
                )),
                error => IngestError::ParseError(format!("{model_file}: {error}")),
            })?;
        lost_geometry.extend(
            read.lost_geometry
                .map(|lost| format!("{model_file}: {lost}")),
        );
        let mut meshes = read.meshes;
        if meshes.is_empty() {
            return Err(IngestError::ParseError(format!(
                "{model_file} holds no geometry"
            )));
        }
        turn_z_up(&mut meshes, source_is_z_up);
        bytes_held += meshes
            .iter()
            .map(tiletopia_ingest::ifc_reader::bytes_held_by_mesh)
            .sum::<u64>();
        if bytes_held > max_bytes_held {
            return Err(IngestError::TooLarge(format!(
                "the {} merged models hold {bytes_held} bytes at {model_file}, past the {max_bytes_held} byte limit",
                model_files.len()
            )));
        }
        merged.append(&mut meshes);
    }
    Ok(ModelRead {
        meshes: merged,
        lost_geometry: join_dropped(&lost_geometry),
    })
}

const MAX_IFC_PIECE_BYTES: u64 = 32 * 1024 * 1024;

fn tile_native(
    job: &JobRecord,
    extension: &str,
    source_is_z_up: bool,
    run: &TilingRun<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let input_path = Path::new(&job.input_path);
    if extension == "ifc" {
        let source = tiletopia_ingest::ifc_reader::mapped_ifc(input_path).map_err(|e| {
            AssetFailure::from(e).prefixed(format!("could not read {}", input_path.display()))
        })?;
        let source_len = u64::try_from(source.len()).unwrap_or(u64::MAX);
        let groups = tiletopia_ingest::ifc_split::group_count(
            source_len,
            run.memory_bytes / MODEL_PEAK_PER_SOURCE_BYTE,
            MAX_IFC_PIECE_BYTES,
        )?;
        if let Some(group_count) = groups {
            return tile_ifc_in_pieces(job, source, group_count, source_is_z_up, run);
        }
        return tile_ifc(job, &source, source_is_z_up, JOB_BUDGET_BYTES, run);
    }

    if citygml_tiling::takes(input_path)? {
        return tile_city_model(job, run);
    }
    if is_landxml(extension) {
        return tile_landxml(job, run);
    }
    let model_files = main_files(input_path)?;
    if passes_the_job_budget(&model_files)? {
        return reality_capture::tile_job(
            job,
            &model_files,
            UpAxis::Y,
            run.output_dir,
            run.memory_bytes,
            &run.progress,
        );
    }

    let crs = upload_crs(&job.placement)?;
    let ModelRead {
        meshes: mut read,
        lost_geometry,
    } = read_model(job, crs.as_ref(), run.memory_bytes)?;
    run.progress.reach(0.3)?;
    if read.is_empty() {
        return Err(AssetFailure::UploadedData(format!(
            "the {extension} holds no geometry"
        )));
    }
    let (meshes, config, source_points) = match crs {
        Some(crs) => {
            turn_z_up(&mut read, source_is_z_up);
            let frame = crate::photogrammetry::placement::place_in_east_north_up(
                &mut read,
                &crate::photogrammetry::placement::Georeference {
                    crs,
                    east_offset: 0.0,
                    north_offset: 0.0,
                },
            )
            .map_err(AssetFailure::UploadedData)?;
            let config = tiletopia_core::mesh_tiler::MeshTilingConfig {
                root_transform: Some(frame.east_north_up_to_ecef),
                content_y_up: true,
                mesh_compression: job.mesh_compression,
                texture_compression: job.texture_compression,
                ..Default::default()
            };
            (
                read.into_iter().map(Into::into).collect::<Vec<TiledMesh>>(),
                config,
                vec![frame.source_origin],
            )
        }
        None => {
            let origin = mesh_origin(None, &job.placement)?;
            let config = mesh_tiling_config(job, &origin, source_is_z_up, extension);
            (
                read.into_iter().map(Into::into).collect::<Vec<TiledMesh>>(),
                config,
                Vec::new(),
            )
        }
    };
    let stats = tiletopia_core::mesh_tiler::tile_meshes_with_progress(
        &meshes,
        run.output_dir,
        &config,
        &run.progress.part(0.3..1.0),
    )?;
    Ok(TiledAsset {
        tiles_written: stats.tile_count as u64,
        dropped_elements: lost_geometry,
        source_points,
    })
}

fn tile_city_model(job: &JobRecord, run: &TilingRun<'_>) -> Result<TiledAsset, AssetFailure> {
    let model = citygml_tiling::placed_city_model(job, run.terrain, run.memory_bytes)?;
    run.progress.reach(0.3)?;
    let config = tiletopia_core::mesh_tiler::MeshTilingConfig {
        root_transform: Some(model.east_north_up_to_ecef),
        content_y_up: true,
        mesh_compression: job.mesh_compression,
        texture_compression: job.texture_compression,
        ..Default::default()
    };
    let meshes: Vec<TiledMesh> = model.meshes.into_iter().map(Into::into).collect();
    let stats = tiletopia_core::mesh_tiler::tile_meshes_with_progress(
        &meshes,
        run.output_dir,
        &config,
        &run.progress.part(0.3..1.0),
    )?;
    Ok(TiledAsset {
        tiles_written: stats.tile_count as u64,
        dropped_elements: model.note,
        source_points: model.source_point.into_iter().collect(),
    })
}

fn tile_landxml(job: &JobRecord, run: &TilingRun<'_>) -> Result<TiledAsset, AssetFailure> {
    let mut land_xml = landxml_reader::read(Path::new(&job.input_path), run.memory_bytes)?;
    let mut hashes = element_store::MeshHashes::default();
    hashes
        .add(&land_xml.surfaces)
        .map_err(AssetFailure::UploadedData)?;
    let LandXmlPlacement {
        origin,
        unused_datum_note,
        source_point,
    } = landxml_placement::place(&mut land_xml, &job.placement)?;
    run.progress.reach(0.2)?;
    let surfaces: Vec<TiledMesh> = land_xml.surfaces.into_iter().map(Into::into).collect();
    element_store::build_store_of_surfaces(run.output_dir, origin, &surfaces, hashes)?;
    run.progress.reach(0.3)?;
    let config = tiletopia_core::mesh_tiler::MeshTilingConfig {
        root_transform: Some(model_to_ecef(origin)),
        content_y_up: true,
        mesh_compression: job.mesh_compression,
        texture_compression: job.texture_compression,
        ..Default::default()
    };
    let stats = tiletopia_core::mesh_tiler::tile_meshes_with_progress(
        &surfaces,
        run.output_dir,
        &config,
        &run.progress.part(0.3..1.0),
    )?;
    let left_out = &land_xml.surfaces_left_out;
    let left_out_note = (!left_out.is_empty()).then(|| {
        format!(
            "surfaces with no visible TIN face are left out: {}",
            left_out.join(", ")
        )
    });
    let notes: Vec<String> = unused_datum_note.into_iter().chain(left_out_note).collect();
    Ok(TiledAsset {
        tiles_written: stats.tile_count as u64,
        dropped_elements: (!notes.is_empty()).then(|| notes.join(". ")),
        source_points: source_point.into_iter().collect(),
    })
}

pub(crate) fn source_points_of_ifc(
    placement: &ModelPlacement,
    ifc_source: &[u8],
) -> Result<Vec<SourcePoint>, IngestError> {
    if placement.position().is_some() {
        return Ok(Vec::new());
    }
    let crs = upload_crs(placement)?;
    let point =
        tiletopia_ingest::ifc_reader::map_conversion_source_point(ifc_source, crs.as_ref())?;
    Ok(point.into_iter().collect())
}

fn tile_ifc(
    job: &JobRecord,
    source: &[u8],
    source_is_z_up: bool,
    max_bytes_held: u64,
    run: &TilingRun<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let output_dir = run.output_dir;
    let meshing = run.progress.part(0.0..0.6);
    let mut origin = mesh_origin(Some(source), &job.placement)?;
    let source_points = source_points_of_ifc(&job.placement, source)?;
    let mut complete_batch = None;
    let mut labels = None;
    let mut bounds = HashMap::new();
    let mut hashes = element_store::MeshHashes::default();
    let mut batch_tiles = None;
    let mut batch_store = None;
    let mut map_conversion = None;

    let read = tiletopia_ingest::ifc_reader::for_each_mesh_batch(
        source,
        max_bytes_held,
        &meshing,
        |scan, batch| {
            if batch.completes_the_model {
                complete_batch = Some(batch);
                return Ok(());
            }
            if batch.meshes.is_empty() {
                return Ok(());
            }
            if batch_tiles.is_none() {
                map_conversion = east_north_up_placement(&job.placement, source, &batch)?;
                if let Some(placement) = &map_conversion {
                    origin = SitePlacement {
                        x_axis_from_east_radians: 0.0,
                        ..placement.origin
                    };
                }
                batch_tiles = Some(MeshBatchTiles::new(
                    output_dir,
                    mesh_tiling_config(job, &origin, source_is_z_up, "ifc"),
                ));
                let store =
                    element_store::ElementStoreBuilder::begin(output_dir, model_origin(&origin));
                batch_store = Some(store.map_err(IngestError::ElementRefused)?);
            }
            if labels.is_none() {
                labels = Some(element_labels(source, scan, model_origin(&origin))?);
            }
            hashes
                .add(&batch.meshes)
                .map_err(tiletopia_ingest::IngestError::ParseError)?;
            let mut meshes = place_ifc_batch(map_conversion.as_ref(), batch.meshes)?;
            remember_bounds(&meshes, &mut bounds);
            batch_store
                .as_mut()
                .expect("the element store is opened with the first batch")
                .add_meshes(&meshes)
                .map_err(IngestError::ElementRefused)?;
            if let Some(labels) = &labels {
                label_meshes(&mut meshes, labels, &bounds);
            }
            batch_tiles
                .as_mut()
                .expect("the batch tileset is opened with the first batch")
                .write_batch(&meshes, &meshing.part(0.0..0.0))?;
            drop(meshes);
            Ok(())
        },
    )?;

    if let Some(batch) = complete_batch {
        if batch.meshes.is_empty() {
            return Err(no_geometry("ifc", read.dropped.summary()));
        }
        hashes
            .add(&batch.meshes)
            .map_err(AssetFailure::UploadedData)?;
        let map_conversion = east_north_up_placement(&job.placement, source, &batch)?;
        let meshes = place_ifc_batch(map_conversion.as_ref(), batch.meshes)?;
        if let Some(placement) = &map_conversion {
            origin = SitePlacement {
                x_axis_from_east_radians: 0.0,
                ..placement.origin
            };
        }
        let meshes = element_store::build_store_and_label_meshes(
            source,
            output_dir,
            model_origin(&origin),
            map_conversion.as_ref(),
            meshes,
            element_store::ElementShapes {
                hash_by_global_id: hashes.finish(),
                cubic_metres_by_express_id: read.cubic_metres_by_express_id,
            },
            Some(&read.scan),
        )?;
        let config = mesh_tiling_config(job, &origin, source_is_z_up, "ifc");
        let stats = tiletopia_core::mesh_tiler::tile_meshes_with_progress(
            &meshes,
            output_dir,
            &config,
            &run.progress.part(0.6..1.0),
        )?;
        return Ok(TiledAsset {
            tiles_written: stats.tile_count as u64,
            dropped_elements: read.dropped.summary(),
            source_points,
        });
    }
    let (Some(batch_tiles), Some(mut store)) = (batch_tiles, batch_store) else {
        return Err(no_geometry("ifc", read.dropped.summary()));
    };
    let stats = batch_tiles.finish()?;
    store.note_shapes(element_store::ElementShapes {
        hash_by_global_id: hashes.finish(),
        cubic_metres_by_express_id: read.cubic_metres_by_express_id,
    });
    store.ingest(
        source,
        &locations_of(&meshes_for_element_locations(bounds), &origin),
        map_conversion.as_ref(),
        &read.scan,
    )?;
    store.finish()?;
    Ok(TiledAsset {
        tiles_written: stats.tile_count as u64,
        dropped_elements: read.dropped.summary(),
        source_points,
    })
}

const IFC_SPLIT_DIRECTORY: &str = "ifc-split";

fn tile_ifc_in_pieces(
    job: &JobRecord,
    source: impl std::ops::Deref<Target = [u8]>,
    group_count: usize,
    source_is_z_up: bool,
    run: &TilingRun<'_>,
) -> Result<TiledAsset, AssetFailure> {
    // std::env::temp_dir can be RAM-backed, and the pieces together outgrow the source
    let split_dir = run.output_dir.join(IFC_SPLIT_DIRECTORY);
    std::fs::create_dir_all(&split_dir)
        .map_err(|error| format!("could not create {}: {error}", split_dir.display()))?;
    let tiled = (|| {
        let pieces = tiletopia_ingest::ifc_split::split_ifc(&source, &split_dir, group_count)?;
        drop(source);
        run.progress.reach(0.1)?;
        tile_split_pieces(job, &pieces, source_is_z_up, run)
    })();
    let _ = std::fs::remove_dir_all(&split_dir);
    tiled
}

struct PieceTiles {
    wrote_tileset: bool,
    dropped: Option<String>,
}

struct PieceWave {
    pieces: std::ops::Range<usize>,
    mesh_bytes_per_piece: u64,
}

fn piece_waves(piece_bytes: &[u64], parallelism: usize, memory_bytes: u64) -> Vec<PieceWave> {
    let mut waves = Vec::new();
    let mut start = 0;
    let mut wave_peak = 0u64;
    for (index, bytes) in piece_bytes.iter().enumerate() {
        let peak = bytes.saturating_mul(MODEL_PEAK_PER_SOURCE_BYTE);
        let wave_is_full =
            index - start == parallelism || wave_peak.saturating_add(peak) > memory_bytes;
        if index > start && wave_is_full {
            waves.push(start..index);
            start = index;
            wave_peak = 0;
        }
        wave_peak = wave_peak.saturating_add(peak);
    }
    if start < piece_bytes.len() {
        waves.push(start..piece_bytes.len());
    }
    waves
        .into_iter()
        .map(|pieces| PieceWave {
            mesh_bytes_per_piece: JOB_BUDGET_BYTES / pieces.len() as u64,
            pieces,
        })
        .collect()
}

struct SplitTiling {
    origin: SitePlacement,
    map_conversion: Option<MapConversionPlacement>,
    child_config: tiletopia_core::mesh_tiler::MeshTilingConfig,
    already_tiled: Mutex<HashSet<String>>,
    store: Mutex<element_store::ElementStoreBuilder>,
}

fn tile_split_pieces(
    job: &JobRecord,
    pieces: &[tiletopia_ingest::ifc_split::IfcPiece],
    source_is_z_up: bool,
    run: &TilingRun<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let output_dir = run.output_dir;
    if pieces.is_empty() {
        return Err(no_geometry("ifc", None));
    }
    let first = tiletopia_ingest::ifc_reader::mapped_ifc(&pieces[0].path)
        .map_err(|error| format!("could not read {}: {error}", pieces[0].path.display()))?;
    let mut origin = mesh_origin(Some(&first), &job.placement)?;
    let source_points = source_points_of_ifc(&job.placement, &first)?;
    let map_conversion = map_conversion_of_unplaced_upload(&job.placement, &first)?;
    if let Some(placement) = &map_conversion {
        origin = SitePlacement {
            x_axis_from_east_radians: 0.0,
            ..placement.origin
        };
    }
    drop(first);

    let parent_config = mesh_tiling_config(job, &origin, source_is_z_up, "ifc");
    let mut child_config = parent_config.clone();
    child_config.root_transform = None;
    let mut parent = MeshBatchTiles::new(output_dir, parent_config);
    let store = element_store::ElementStoreBuilder::begin(output_dir, model_origin(&origin))?;
    let tiling = SplitTiling {
        origin,
        map_conversion,
        child_config,
        already_tiled: Mutex::new(HashSet::new()),
        store: Mutex::new(store),
    };
    let piece_bytes = pieces
        .iter()
        .map(|piece| {
            std::fs::metadata(&piece.path)
                .map(|metadata| metadata.len())
                .map_err(|error| format!("could not read {}: {error}", piece.path.display()))
        })
        .collect::<Result<Vec<u64>, String>>()?;
    let runtime = tokio::runtime::Handle::current();
    let parallelism = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    let mut outcomes = Vec::with_capacity(pieces.len());
    let tiled_pieces = run.progress.part(0.1..1.0).steps(pieces.len());
    for wave in piece_waves(&piece_bytes, parallelism, run.memory_bytes) {
        std::thread::scope(|scope| {
            let handles: Vec<_> = pieces[wave.pieces.clone()]
                .iter()
                .zip(wave.pieces.clone())
                .map(|(piece, index)| {
                    let runtime = &runtime;
                    let tiling = &tiling;
                    let tiled_pieces = &tiled_pieces;
                    let stops_when_cancelled = run.progress.part(0.0..0.0);
                    let max_bytes_held = wave.mesh_bytes_per_piece;
                    scope.spawn(move || {
                        let _entered = runtime.enter();
                        let source = tiletopia_ingest::ifc_reader::mapped_ifc(&piece.path)
                            .map_err(|error| {
                                format!("could not read {}: {error}", piece.path.display())
                            })?;
                        let piece_dir =
                            output_dir.join(IFC_PIECE_DIRECTORY).join(index.to_string());
                        let outcome = tile_one_piece(
                            &source,
                            &piece_dir,
                            max_bytes_held,
                            tiling,
                            &stops_when_cancelled,
                        );
                        drop(source);
                        let _ = std::fs::remove_file(&piece.path);
                        let tiles = outcome?;
                        tiled_pieces.finish(1)?;
                        Ok((index, tiles))
                    })
                })
                .collect();
            for handle in handles {
                outcomes.push(handle.join().unwrap_or_else(|_| {
                    Err(AssetFailure::Server("an IFC piece panicked".to_string()))
                }));
            }
        });
    }
    let mut dropped = Vec::new();
    let mut saw_tiles = false;
    for outcome in outcomes {
        let (index, tiles) = outcome?;
        if let Some(summary) = tiles.dropped {
            dropped.push(summary);
        }
        if tiles.wrote_tileset {
            saw_tiles = true;
            let piece_dir = output_dir.join(IFC_PIECE_DIRECTORY).join(index.to_string());
            parent.adopt_tileset(
                &piece_dir.join("tileset.json"),
                format!("{IFC_PIECE_DIRECTORY}/{index}/tileset.json"),
            )?;
        }
    }
    if !saw_tiles {
        return Err(no_geometry("ifc", join_dropped(&dropped)));
    }
    tiling
        .store
        .into_inner()
        .map_err(|_| "the element store was poisoned".to_string())?
        .finish()?;
    let stats = parent.finish()?;
    Ok(TiledAsset {
        tiles_written: stats.tile_count as u64,
        dropped_elements: join_dropped(&dropped),
        source_points,
    })
}

fn tile_one_piece(
    source: &[u8],
    piece_dir: &Path,
    max_bytes_held: u64,
    tiling: &SplitTiling,
    progress: &TilingProgress<'_>,
) -> Result<PieceTiles, AssetFailure> {
    let mut complete_meshes = None;
    let mut labels = None;
    let mut bounds = HashMap::new();
    let mut hashes = element_store::MeshHashes::default();
    let mut batch_tiles = None;
    let mut saw_mesh = false;
    let read = tiletopia_ingest::ifc_reader::for_each_mesh_batch(
        source,
        max_bytes_held,
        progress,
        |scan, batch| {
            if batch.completes_the_model {
                complete_meshes = Some(batch.meshes);
                return Ok(());
            }
            if batch.meshes.is_empty() {
                return Ok(());
            }
            if labels.is_none() {
                labels = Some(element_labels(source, scan, model_origin(&tiling.origin))?);
            }
            let meshes = untiled_meshes(batch.meshes, &tiling.already_tiled)
                .map_err(|reason| IngestError::Io(std::io::Error::other(reason)))?;
            if meshes.is_empty() {
                return Ok(());
            }
            saw_mesh = true;
            if batch_tiles.is_none() {
                batch_tiles = Some(MeshBatchTiles::new(piece_dir, tiling.child_config.clone()));
            }
            hashes
                .add(&meshes)
                .map_err(tiletopia_ingest::IngestError::ParseError)?;
            let mut meshes = place_ifc_batch(tiling.map_conversion.as_ref(), meshes)?;
            remember_bounds(&meshes, &mut bounds);
            tiling
                .store
                .lock()
                .map_err(|_| "the element store was poisoned".to_string())
                .and_then(|mut store| store.add_meshes(&meshes))
                .map_err(IngestError::ElementRefused)?;
            if let Some(labels) = &labels {
                label_meshes(&mut meshes, labels, &bounds);
            }
            batch_tiles
                .as_mut()
                .expect("the piece tileset opens with the first mesh")
                .write_batch(&meshes, progress)?;
            Ok(())
        },
    )?;

    if let Some(meshes) = complete_meshes {
        let meshes = untiled_meshes(meshes, &tiling.already_tiled)?;
        hashes.add(&meshes).map_err(AssetFailure::UploadedData)?;
        let mut meshes = place_ifc_batch(tiling.map_conversion.as_ref(), meshes)?;
        remember_bounds(&meshes, &mut bounds);
        let locations = locations_of(&meshes, &tiling.origin);
        let mesh_labels = {
            let mut store = tiling
                .store
                .lock()
                .map_err(|_| "the element store was poisoned".to_string())?;
            store.add_meshes(&meshes)?;
            store.note_shapes(element_store::ElementShapes {
                hash_by_global_id: hashes.finish(),
                cubic_metres_by_express_id: read.cubic_metres_by_express_id,
            });
            store.ingest(
                source,
                &locations,
                tiling.map_conversion.as_ref(),
                &read.scan,
            )?
        };
        if meshes.is_empty() {
            return Ok(PieceTiles {
                wrote_tileset: false,
                dropped: read.dropped.summary(),
            });
        }
        label_meshes(&mut meshes, &mesh_labels, &bounds);
        tiletopia_core::mesh_tiler::tile_meshes_with_progress(
            &meshes,
            piece_dir,
            &tiling.child_config,
            progress,
        )?;
        return Ok(PieceTiles {
            wrote_tileset: true,
            dropped: read.dropped.summary(),
        });
    }

    let locations = locations_of(&meshes_for_element_locations(bounds), &tiling.origin);
    {
        let mut store = tiling
            .store
            .lock()
            .map_err(|_| "the element store was poisoned".to_string())?;
        store.note_shapes(element_store::ElementShapes {
            hash_by_global_id: hashes.finish(),
            cubic_metres_by_express_id: read.cubic_metres_by_express_id,
        });
        store.ingest(
            source,
            &locations,
            tiling.map_conversion.as_ref(),
            &read.scan,
        )?;
    };
    if !saw_mesh {
        return Ok(PieceTiles {
            wrote_tileset: false,
            dropped: read.dropped.summary(),
        });
    }
    batch_tiles.expect("a piece batch was written").finish()?;
    Ok(PieceTiles {
        wrote_tileset: true,
        dropped: read.dropped.summary(),
    })
}

fn join_dropped(dropped: &[String]) -> Option<String> {
    if dropped.is_empty() {
        None
    } else {
        Some(dropped.join(" "))
    }
}

fn locations_of(
    meshes: &[TiledMesh],
    origin: &SitePlacement,
) -> HashMap<String, tiletopia_ingest::ifc_elements::ElementLocation> {
    tiletopia_ingest::ifc_elements::element_locations(
        meshes
            .iter()
            .filter_map(|mesh| Some((mesh.asset_id.as_deref()?, mesh.positions.as_slice()))),
        model_origin(origin),
    )
}

fn untiled_meshes(
    meshes: Vec<tiletopia_ingest::MeshData>,
    already_tiled: &Mutex<HashSet<String>>,
) -> Result<Vec<tiletopia_ingest::MeshData>, String> {
    let mut tiled = already_tiled
        .lock()
        .map_err(|_| "the tiled-element set was poisoned".to_string())?;
    let meshes: Vec<tiletopia_ingest::MeshData> = meshes
        .into_iter()
        .filter(|mesh| mesh.asset_id.as_ref().is_none_or(|id| !tiled.contains(id)))
        .collect();
    for mesh in &meshes {
        if let Some(id) = &mesh.asset_id {
            tiled.insert(id.clone());
        }
    }
    Ok(meshes)
}

fn no_geometry(extension: &str, dropped_elements: Option<String>) -> AssetFailure {
    AssetFailure::UploadedData(match dropped_elements {
        Some(dropped_elements) => {
            format!("the {extension} holds no geometry: {dropped_elements}")
        }
        None => format!("the {extension} holds no geometry"),
    })
}

fn model_origin(origin: &SitePlacement) -> tiletopia_ingest::ifc_elements::ModelOrigin {
    tiletopia_ingest::ifc_elements::ModelOrigin {
        longitude: origin.longitude,
        latitude: origin.latitude,
        height: origin.elevation,
        x_axis_from_east_radians: origin.x_axis_from_east_radians,
        model_point: [0.0; 3],
    }
}

fn mesh_tiling_config(
    job: &JobRecord,
    origin: &SitePlacement,
    source_is_z_up: bool,
    extension: &str,
) -> tiletopia_core::mesh_tiler::MeshTilingConfig {
    // the tileset's frame is the ENU one the root transform names, so a z-up
    // source rotates the written glTF only
    tiletopia_core::mesh_tiler::MeshTilingConfig {
        root_transform: Some(model_to_ecef(model_origin(origin))),
        content_y_up: source_is_z_up,
        mesh_compression: job.mesh_compression,
        texture_compression: job.texture_compression,
        cad_edges: extension == "ifc",
        ..Default::default()
    }
}

fn place_ifc_batch(
    map_conversion: Option<&MapConversionPlacement>,
    mut meshes: Vec<tiletopia_ingest::MeshData>,
) -> Result<Vec<TiledMesh>, tiletopia_ingest::IngestError> {
    if let Some(placement) = map_conversion {
        placement.place_in_east_north_up(&mut meshes)?;
    }
    Ok(meshes.into_iter().map(Into::into).collect())
}

fn element_labels(
    source: &[u8],
    scan: &tiletopia_ingest::ifc_elements::IfcScan,
    origin: tiletopia_ingest::ifc_elements::ModelOrigin,
) -> Result<HashMap<String, (String, Option<String>)>, tiletopia_ingest::IngestError> {
    let locations = HashMap::<String, tiletopia_ingest::ifc_elements::ElementLocation>::new();
    let mut labels = HashMap::new();
    tiletopia_ingest::ifc_elements::extract_elements_from_scan(
        source,
        scan,
        &locations,
        origin,
        None,
        |element| {
            labels.insert(element.global_id, (element.class, element.storey));
            Ok(())
        },
    )?;
    Ok(labels)
}

struct ElementBounds {
    minimum: [f64; 3],
    maximum: [f64; 3],
}

fn remember_bounds(meshes: &[TiledMesh], bounds: &mut HashMap<String, ElementBounds>) {
    for mesh in meshes {
        let Some(element_id) = mesh.asset_id.as_deref() else {
            continue;
        };
        let mut finite = None;
        for position in &mesh.positions {
            if !position.iter().all(|coordinate| coordinate.is_finite()) {
                continue;
            }
            let (minimum, maximum) = finite.get_or_insert((*position, *position));
            for axis in 0..3 {
                minimum[axis] = minimum[axis].min(position[axis]);
                maximum[axis] = maximum[axis].max(position[axis]);
            }
        }
        if let Some((minimum, maximum)) = finite {
            let entry = bounds
                .entry(element_id.to_string())
                .or_insert(ElementBounds { minimum, maximum });
            for axis in 0..3 {
                entry.minimum[axis] = entry.minimum[axis].min(minimum[axis]);
                entry.maximum[axis] = entry.maximum[axis].max(maximum[axis]);
            }
        }
    }
}

fn label_meshes(
    meshes: &mut [TiledMesh],
    labels: &HashMap<String, (String, Option<String>)>,
    bounds: &HashMap<String, ElementBounds>,
) {
    for mesh in meshes {
        let Some(element_id) = mesh.asset_id.as_deref() else {
            continue;
        };
        if !bounds.contains_key(element_id) {
            continue;
        }
        let Some((class, storey)) = labels.get(element_id) else {
            continue;
        };
        mesh.class = Some(class.clone());
        mesh.storey = storey.clone();
    }
}

fn meshes_for_element_locations(bounds: HashMap<String, ElementBounds>) -> Vec<TiledMesh> {
    bounds
        .into_iter()
        .map(|(asset_id, bounds)| TiledMesh {
            positions: vec![bounds.minimum, bounds.maximum],
            normals: Vec::new(),
            texcoords: Vec::new(),
            indices: Vec::new(),
            name: String::new(),
            asset_id: Some(asset_id),
            class: None,
            storey: None,
            base_color_factor: None,
            texture: None,
            element_color: None,
            drawing: None,
            double_sided: false,
        })
        .collect()
}

pub(crate) fn model_to_ecef(origin: tiletopia_ingest::ifc_elements::ModelOrigin) -> [f64; 16] {
    with_x_axis_from_east(
        tiletopia_core::spatial::enu_to_ecef_matrix(
            origin.latitude.to_radians(),
            origin.longitude.to_radians(),
            origin.height,
        ),
        origin.x_axis_from_east_radians,
    )
}

fn with_x_axis_from_east(east_north_up: [f64; 16], x_axis_from_east_radians: f64) -> [f64; 16] {
    let (sine, cosine) = x_axis_from_east_radians.sin_cos();
    let mut rotated = east_north_up;
    for row in 0..3 {
        rotated[row] = cosine * east_north_up[row] + sine * east_north_up[4 + row];
        rotated[4 + row] = cosine * east_north_up[4 + row] - sine * east_north_up[row];
    }
    rotated
}

fn mesh_origin(
    ifc_source: Option<&[u8]>,
    placement: &ModelPlacement,
) -> Result<SitePlacement, AssetFailure> {
    if let Some(position) = placement.position() {
        let x_axis_from_east_radians = match (
            placement.source_options.x_axis_from_east_degrees,
            ifc_source,
        ) {
            (Some(degrees), _) => degrees.to_radians(),
            (None, Some(source)) => tiletopia_ingest::ifc_reader::x_axis_from_east_radians(source)?,
            (None, None) => 0.0,
        };
        return Ok(SitePlacement {
            longitude: position.longitude_degrees,
            latitude: position.latitude_degrees,
            elevation: position.ellipsoid_height,
            x_axis_from_east_radians,
        });
    }

    // an IFC is always tiled natively, so the jar is no answer for one
    let source =
        ifc_source.ok_or_else(|| AssetFailure::UploadedData(NO_PLACEMENT_ERROR.to_string()))?;

    tiletopia_ingest::ifc_reader::site_placement(source, upload_crs(placement)?.as_ref())?
        .ok_or_else(|| {
            AssetFailure::UploadedData(
                "the IFC has no site coordinates, upload it with longitude and latitude"
                    .to_string(),
            )
        })
}

#[cfg(test)]
mod tiler_overlap {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    // a tiler stays this long for a second one to overlap it, which an unlocked second tiler reaches first
    const OVERLAP_WAIT: Duration = Duration::from_secs(1);

    #[derive(Default, Clone, Copy)]
    pub(super) struct Counts {
        running: usize,
        pub(super) entered: usize,
        pub(super) most_running: usize,
    }

    #[derive(Default)]
    pub(super) struct Probe {
        counts: Mutex<Counts>,
        tiler_entered: Condvar,
    }

    pub(super) struct RunningTiler<'probe>(&'probe Probe);

    impl Drop for RunningTiler<'_> {
        fn drop(&mut self) {
            self.0.counts.lock().unwrap().running -= 1;
        }
    }

    impl Probe {
        pub(super) fn enter(&self) -> RunningTiler<'_> {
            let mut counts = self.counts.lock().unwrap();
            counts.running += 1;
            counts.entered += 1;
            counts.most_running = counts.most_running.max(counts.running);
            self.tiler_entered.notify_all();
            let waited = self
                .tiler_entered
                .wait_timeout_while(counts, OVERLAP_WAIT, |counts| counts.running < 2)
                .unwrap();
            drop(waited);
            RunningTiler(self)
        }

        pub(super) fn counts(&self) -> Counts {
            *self.counts.lock().unwrap()
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::elevation::TASK_MEMORY_BYTES;
    use crate::user_storage::DEFAULT_STORAGE_LIMIT_BYTES;

    fn run_into(output_dir: &Path) -> TilingRun<'_> {
        static NO_TERRAIN: TerrainAccess = TerrainAccess {
            base_tiling: None,
            global_ground: None,
        };
        TilingRun {
            output_dir,
            external_tiler_jar: None,
            memory_bytes: JOB_BUDGET_BYTES,
            terrain: &NO_TERRAIN,
            progress: TilingProgress::unreported(),
        }
    }

    const THREE_POINT_PLY: &str = "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\n\
        property float y\nproperty float z\nproperty uchar red\nproperty uchar green\n\
        property uchar blue\nend_header\n1 2 3 255 0 0\n4 5 6 0 255 0\n7 8 9 0 0 255\n";

    fn geocentric_placement() -> ModelPlacement {
        ModelPlacement {
            crs: Some("EPSG:4978".to_string()),
            ..Default::default()
        }
    }

    async fn queue_with_point_cloud_job(queue: &JobQueue, data_dir: &Path) -> JobRecord {
        let asset = crate::Asset {
            id: Uuid::new_v4(),
            name: "scan.ply".to_string(),
            asset_type: AssetType::PointCloud,
            status: crate::AssetStatus::Uploading,
            created_at: jiff::Timestamp::now(),
            tile_count: 0,
            size_bytes: 0,
            description: String::new(),
            tags: Vec::new(),
            owner_id: None,
            tile_access: crate::asset_tiles::TileAccess::private(),
            converted_from: None,
        };
        queue.db.create_asset(&asset).await.unwrap();
        let input_dir = data_dir.join(asset.id.to_string()).join("input");
        std::fs::create_dir_all(&input_dir).unwrap();
        let input = input_dir.join("scan.ply");
        std::fs::write(&input, THREE_POINT_PLY).unwrap();
        queue
            .submit(
                asset.id,
                input.to_string_lossy().into_owned(),
                geocentric_placement(),
                MeshCompression::None,
                TextureCompression::None,
                PhotogrammetryPreset::Default,
            )
            .await
            .unwrap()
    }

    async fn queue_in(data_dir: &Path, tiling_memory_bytes: u64) -> JobQueue {
        // sqlite shared-cache memory databases answer concurrent writers with table locks
        let db_url = format!("sqlite://{}?mode=rwc", data_dir.join("jobs.db").display());
        let db = Arc::new(Database::new(&db_url).await.unwrap());
        db.migrate().await.unwrap();
        JobQueue::new(
            Arc::clone(&db),
            data_dir.to_path_buf(),
            Arc::new(UserStorage::new(
                Arc::clone(&db),
                data_dir.to_path_buf(),
                DEFAULT_STORAGE_LIMIT_BYTES,
            )),
            None,
            None,
            Arc::new(WebhookQueue::new(
                db,
                platform_webhook::PrivateHosts::Refused,
            )),
            BuildSlots::default(),
            None,
            tiling_memory_bytes,
            None,
        )
    }

    async fn only_queued_job(queue: &JobQueue) -> QueuedJob {
        let mut queued = queue.db.queued_jobs().await.unwrap();
        assert_eq!(queued.len(), 1);
        queued.remove(0)
    }

    #[tokio::test]
    async fn a_job_that_gave_way_is_queued_again_unless_it_was_cancelled_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let queue = queue_in(dir.path(), JOB_BUDGET_BYTES).await;
        let job = queue_with_point_cloud_job(&queue, dir.path()).await;
        let memory = queue
            .memory_needed(&only_queued_job(&queue).await, AssetType::PointCloud)
            .await;

        let started = queue.next_startable_job().await.unwrap().unwrap();
        queue.queue_again(&job, started.place).await.unwrap();
        let again = only_queued_job(&queue).await;
        assert!(again.has_given_way);
        assert!(again.job.started_at.is_none());
        // a job that was running when the server stopped takes the most one job gets
        let memory_again = queue.memory_needed(&again, AssetType::PointCloud).await;
        assert_eq!(memory_again.least_bytes, memory.least_bytes);
        assert!(memory.least_bytes < queue.most_bytes_of_a_job());

        // a server that ends now leaves the job queued
        let recovered = queue.recover_interrupted_jobs().await.unwrap();
        assert_eq!((recovered.requeued, recovered.failed), (0, 0));
        let started = queue.next_startable_job().await.unwrap().unwrap();
        // and one that ends while the op is being stopped queues it at its next start
        let recovered = queue.recover_interrupted_jobs().await.unwrap();
        assert_eq!((recovered.requeued, recovered.failed), (1, 0));
        drop(started);
        let interrupted = queue
            .memory_needed(&only_queued_job(&queue).await, AssetType::PointCloud)
            .await;
        assert_eq!(interrupted.least_bytes, queue.most_bytes_of_a_job());

        let started = queue.next_startable_job().await.unwrap().unwrap();
        assert!(matches!(
            queue.cancel(job.id).await.unwrap(),
            Cancellation::Stopping
        ));
        queue.queue_again(&job, started.place).await.unwrap();
        let ended = queue.db.get_job(job.id).await.unwrap().unwrap();
        assert_eq!(ended.status, JobStatus::Cancelled);
    }

    #[tokio::test]
    async fn a_file_past_the_most_one_job_gets_takes_no_more_than_that() {
        let dir = tempfile::tempdir().unwrap();
        let queue = queue_in(dir.path(), 4 * JOB_BUDGET_BYTES).await;
        let job = queue_with_point_cloud_job(&queue, dir.path()).await;
        let many_points = THREE_POINT_PLY.replace("vertex 3", "vertex 900000000");
        std::fs::write(&job.input_path, many_points).unwrap();
        let memory = queue
            .memory_needed(&only_queued_job(&queue).await, AssetType::PointCloud)
            .await;
        assert_eq!(memory.least_bytes, 3 * JOB_BUDGET_BYTES);
    }

    async fn most_tilers_at_once(tiling_memory_bytes: u64) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let queue = Arc::new(queue_in(dir.path(), tiling_memory_bytes).await);
        let jobs = [
            queue_with_point_cloud_job(&queue, dir.path()).await,
            queue_with_point_cloud_job(&queue, dir.path()).await,
        ];
        let worker = Arc::clone(&queue).start().await;
        for job in jobs {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            loop {
                let stored = queue.db.get_job(job.id).await.unwrap().unwrap();
                if stored.status == JobStatus::Done {
                    break;
                }
                assert_ne!(stored.status, JobStatus::Failed, "{:?}", stored.error);
                assert!(std::time::Instant::now() < deadline, "{:?}", stored.status);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        worker.abort();
        let counts = queue.tiler_overlap_probe.counts();
        assert_eq!(counts.entered, 2);
        counts.most_running
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn jobs_tile_at_once_only_while_their_memory_fits() {
        assert_eq!(most_tilers_at_once(LEAST_JOB_MEMORY_BYTES).await, 1);
        assert_eq!(most_tilers_at_once(4 * LEAST_JOB_MEMORY_BYTES).await, 2);
    }

    #[test]
    fn a_ktx2_capture_has_2048_atlases_with_the_least_and_the_most_memory_it_can_get() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("city.obj");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(JOB_BUDGET_BYTES)
            .unwrap();
        let mut job = dxf_job(&path, None);
        job.texture_compression = TextureCompression::Ktx2;
        let memory = memory_needed(&AssetType::Model, &job);
        for bytes in [memory.least_bytes, memory.most_bytes] {
            assert_eq!(
                CaptureWorkers::that_fit(bytes, job.texture_compression).ktx2_atlas_side,
                Ktx2AtlasSide::Texels2048
            );
        }
    }

    #[test]
    fn a_mesh_and_a_vector_job_tile_natively_and_extruded_polygons_need_the_external_tiler() {
        let dir = tempfile::tempdir().unwrap();

        let mesh = dir.path().join("cube.obj");
        std::fs::write(&mesh, "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n").unwrap();
        let mesh_dir = dir.path().join("mesh_asset");
        tile(
            &AssetType::Model,
            &dxf_job(&mesh, None),
            &run_into(&mesh_dir),
        )
        .unwrap();
        assert!(mesh_dir.join("tileset.json").exists());

        let polygon = |properties: &str| {
            format!(
                r#"{{"type":"Feature","properties":{properties},"geometry":{{"type":"Polygon","coordinates":[[[7,47],[7.1,47],[7.1,47.1],[7,47]]]}}}}"#
            )
        };
        let flat = dir.path().join("parks.geojson");
        std::fs::write(&flat, polygon(r#"{"name":"park"}"#)).unwrap();
        let flat_dir = dir.path().join("flat_asset");
        let tiled = tile(
            &AssetType::Vector,
            &dxf_job(&flat, None),
            &run_into(&flat_dir),
        )
        .unwrap();
        assert_eq!(tiled.tiles_written, 1);
        assert!(flat_dir.join("tiles/0.glb").exists());

        for (extension, contents) in [
            ("geojson", polygon(r#"{"height":12}"#)),
            (
                "kml",
                "<kml><Placemark><Model><Link/></Model></Placemark></kml>".to_string(),
            ),
        ] {
            let vector = dir.path().join(format!("places.{extension}"));
            std::fs::write(&vector, contents).unwrap();
            let vector_dir = dir.path().join(format!("{extension}_asset"));
            let error = tile(
                &AssetType::Vector,
                &dxf_job(&vector, None),
                &run_into(&vector_dir),
            )
            .unwrap_err();
            assert!(matches!(error, AssetFailure::Server(_)), "{error:?}");
            let error = error.to_string();
            assert!(error.contains("TILETOPIA_MAGO_JAR"), "{extension}: {error}");
            assert!(!vector_dir.join("tileset.json").exists(), "{extension}");
        }
    }

    const Z_UP: Tiler = Tiler::Native {
        source_is_z_up: true,
    };
    const Y_UP: Tiler = Tiler::Native {
        source_is_z_up: false,
    };

    #[test]
    fn meshes_are_tiled_natively_and_vectors_go_to_mago() {
        assert_eq!(tiler_for("ifc").unwrap(), Z_UP);
        assert_eq!(tiler_for("gltf").unwrap(), Y_UP);
        assert_eq!(tiler_for("glb").unwrap(), Y_UP);
        assert_eq!(tiler_for("obj").unwrap(), Y_UP);
        assert_eq!(tiler_for("fbx").unwrap(), Y_UP);
        assert_eq!(tiler_for("dae").unwrap(), Y_UP);
        assert_eq!(tiler_for("dxf").unwrap(), Z_UP);
        assert_eq!(tiler_for("dwg").unwrap(), Z_UP);
        assert_eq!(tiler_for("gml").unwrap(), Z_UP);
        assert_eq!(tiler_for("xml").unwrap(), Z_UP);
        assert_eq!(tiler_for("landxml").unwrap(), Z_UP);
        for extension in [
            "geojson", "json", "topojson", "gpkg", "kml", "kmz", "shp", "gdb",
        ] {
            assert_eq!(tiler_for(extension).unwrap(), Tiler::Vector);
        }
    }

    const UNITLESS_TRIANGLE_DXF: &str = "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n0\n0\nENDSEC\n\
        0\nSECTION\n2\nENTITIES\n0\n3DFACE\n\
        10\n0\n20\n0\n30\n0\n11\n1000\n21\n0\n31\n0\n\
        12\n0\n22\n1000\n32\n0\n13\n0\n23\n1000\n33\n0\n\
        0\nENDSEC\n0\nEOF\n";

    fn dxf_job(input_path: &Path, units: Option<&str>) -> JobRecord {
        JobRecord {
            id: Uuid::new_v4(),
            asset_id: Uuid::new_v4(),
            status: JobStatus::Queued,
            progress: 0.0,
            input_path: input_path.to_string_lossy().into_owned(),
            output_format: "3dtiles".to_string(),
            created_at: jiff::Timestamp::now(),
            started_at: None,
            completed_at: None,
            error: None,
            points_processed: 0,
            tiles_written: 0,
            placement: ModelPlacement {
                longitude: Some(10.0),
                latitude: Some(20.0),
                units: units.map(str::to_string),
                ..Default::default()
            },
            mesh_compression: MeshCompression::None,
            texture_compression: TextureCompression::None,
            photogrammetry_preset: PhotogrammetryPreset::Default,
        }
    }

    #[test]
    fn a_unitless_dxf_tiles_only_at_the_scale_its_units_field_names() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("face.dxf");
        std::fs::write(&input, UNITLESS_TRIANGLE_DXF).unwrap();
        let asset_dir = dir.path().join("asset");

        let error = tile(
            &AssetType::Model,
            &dxf_job(&input, None),
            &run_into(&asset_dir),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("$INSUNITS"), "{error}");

        tile(
            &AssetType::Model,
            &dxf_job(&input, Some("millimetres")),
            &run_into(&asset_dir),
        )
        .unwrap();
        let json = std::fs::read_to_string(asset_dir.join("tileset.json")).unwrap();
        let tileset: tiletopia_core::Tileset = serde_json::from_str(&json).unwrap();
        let tiletopia_core::BoundingVolume::Box { r#box } = tileset.root.bounding_volume else {
            panic!("mesh root is not a box");
        };
        // a 1000 by 1000 millimetre triangle is a metre square box, z up
        assert!((r#box[3] - 0.5).abs() < 1e-6, "{:?}", r#box);
        assert!((r#box[7] - 0.5).abs() < 1e-6, "{:?}", r#box);
        assert!(r#box[11].abs() < 1e-6, "{:?}", r#box);
    }

    #[test]
    fn a_dxf_job_names_the_solid_it_could_not_draw() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("face.dxf");
        let with_a_solid = UNITLESS_TRIANGLE_DXF
            .replace("ENTITIES\n", "ENTITIES\n0\n3DSOLID\n5\n2B\n1\nno shape\n");
        std::fs::write(&input, with_a_solid).unwrap();
        let tiled = tile(
            &AssetType::Model,
            &dxf_job(&input, Some("millimetres")),
            &run_into(&dir.path().join("asset")),
        )
        .unwrap();
        let dropped = tiled.dropped_elements.unwrap();
        assert!(dropped.contains("3DSOLID 2B"), "{dropped}");
    }

    #[test]
    fn a_quarter_turn_points_the_model_x_axis_north() {
        let east_north_up = tiletopia_core::spatial::enu_to_ecef_matrix(
            20f64.to_radians(),
            10f64.to_radians(),
            0.0,
        );

        let rotated = with_x_axis_from_east(east_north_up, std::f64::consts::FRAC_PI_2);

        for row in 0..3 {
            assert!((rotated[row] - east_north_up[4 + row]).abs() < 1e-12);
            assert!((rotated[4 + row] + east_north_up[row]).abs() < 1e-12);
        }
        assert_eq!(rotated[8..], east_north_up[8..]);
    }

    #[test]
    fn no_rotation_leaves_the_east_north_up_frame_alone() {
        let east_north_up = tiletopia_core::spatial::enu_to_ecef_matrix(
            20f64.to_radians(),
            10f64.to_radians(),
            0.0,
        );

        assert_eq!(with_x_axis_from_east(east_north_up, 0.0), east_north_up);
    }

    const BOXES_EASTING: f64 = 600_000.0;
    const BOXES_NORTHING: f64 = 5_000_000.0;
    const BOXES_HEIGHT: f64 = 100.0;
    // the model's x axis points 36.87 degrees north of grid east
    const BOXES_X_AXIS_ABSCISSA: f64 = 0.8;
    const BOXES_X_AXIS_ORDINATE: f64 = 0.6;
    const BOX_HALF_HEIGHT_METRES: f64 = 1.5;
    // the BIM placement check allows 0.1 m or 0.1 percent of the distance from the map origin, whichever is larger
    const LEAST_PLACEMENT_TOLERANCE_METRES: f64 = 0.1;
    const PLACEMENT_TOLERANCE_SHARE_OF_DISTANCE: f64 = 0.001;
    const CONTENT_TOLERANCE_METRES: f64 = 1e-3;

    pub(crate) fn two_boxes_ifc(far_box_x_metres: f64) -> String {
        format!(
            "ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');\n\
             FILE_NAME('boxes.ifc','2024-01-01',(''),(''),'','','');\nFILE_SCHEMA(('IFC4'));\n\
             ENDSEC;\nDATA;\n\
             #1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);\n\
             #10=IFCCARTESIANPOINT((0.,0.,0.));\n\
             #11=IFCAXIS2PLACEMENT3D(#10,$,$);\n\
             #12=IFCLOCALPLACEMENT($,#11);\n\
             #20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);\n\
             #21=IFCDIRECTION((0.,0.,1.));\n\
             #22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);\n\
             #30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));\n\
             #31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));\n\
             #40=IFCWALL('0002',$,'NearBox',$,$,#12,#31,$,$);\n\
             #50=IFCCARTESIANPOINT(({far_box_x_metres:.1},0.,0.));\n\
             #51=IFCAXIS2PLACEMENT3D(#50,$,$);\n\
             #52=IFCLOCALPLACEMENT($,#51);\n\
             #53=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,4.0,2.0);\n\
             #54=IFCEXTRUDEDAREASOLID(#53,#11,#21,3.0);\n\
             #55=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#54));\n\
             #56=IFCPRODUCTDEFINITIONSHAPE($,$,(#55));\n\
             #57=IFCWALL('0003',$,'FarBox',$,$,#52,#56,$,$);\n\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION($,#60,{BOXES_EASTING:.1},{BOXES_NORTHING:.1},{BOXES_HEIGHT:.1},\
             {BOXES_X_AXIS_ABSCISSA:.1},{BOXES_X_AXIS_ORDINATE:.1},1.);\n\
             ENDSEC;\nEND-ISO-10303-21;\n"
        )
    }

    fn box_local_centers(far_box_x_metres: f64) -> [[f64; 3]; 2] {
        [
            [0.0, 0.0, BOX_HALF_HEIGHT_METRES],
            [far_box_x_metres, 0.0, BOX_HALF_HEIGHT_METRES],
        ]
    }

    fn expected_ecef_of(local: [f64; 3]) -> [f64; 3] {
        use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};
        let geodetic = Transformer::new(
            CrsDef::Epsg(u32::from(UTM_32_NORTH_EPSG)),
            CrsDef::Epsg(4326),
        )
        .transform(Coord3D {
            x: BOXES_EASTING + BOXES_X_AXIS_ABSCISSA * local[0] - BOXES_X_AXIS_ORDINATE * local[1],
            y: BOXES_NORTHING + BOXES_X_AXIS_ORDINATE * local[0] + BOXES_X_AXIS_ABSCISSA * local[1],
            z: BOXES_HEIGHT + local[2],
        })
        .unwrap();
        let ecef = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(4978))
            .transform(geodetic)
            .unwrap();
        [ecef.x, ecef.y, ecef.z]
    }

    fn distance_between(from: [f64; 3], to: [f64; 3]) -> f64 {
        from.iter()
            .zip(to)
            .map(|(start, end)| (end - start).powi(2))
            .sum::<f64>()
            .sqrt()
    }

    fn assert_within_placement_tolerance(
        content_center: [f64; 3],
        root: &[f64; 16],
        local: [f64; 3],
    ) {
        let placed: [f64; 3] = std::array::from_fn(|row| {
            (0..3)
                .map(|column| root[4 * column + row] * content_center[column])
                .sum::<f64>()
                + root[12 + row]
        });
        let expected = expected_ecef_of(local);
        let tolerance = LEAST_PLACEMENT_TOLERANCE_METRES.max(
            PLACEMENT_TOLERANCE_SHARE_OF_DISTANCE
                * distance_between(expected_ecef_of([0.0; 3]), expected),
        );
        let error = distance_between(placed, expected);
        assert!(
            error <= tolerance,
            "the box at {local:?} is {error} m from {expected:?}, over the {tolerance} m tolerance"
        );
    }

    fn push_leaf_vertices_in_the_tile_frame(
        tile: &serde_json::Value,
        asset_dir: &Path,
        vertices: &mut Vec<[f64; 3]>,
    ) {
        if let Some(children) = tile["children"]
            .as_array()
            .filter(|children| !children.is_empty())
        {
            for child in children {
                push_leaf_vertices_in_the_tile_frame(child, asset_dir, vertices);
            }
            return;
        }
        let Some(uri) = tile["content"]["uri"].as_str() else {
            return;
        };
        let bytes = std::fs::read(asset_dir.join(uri)).unwrap();
        let glb = gltf::Glb::from_slice(&bytes).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&glb.json).unwrap();
        let bin = glb.bin.expect("a binary chunk");
        for node in json["nodes"].as_array().unwrap() {
            let Some(mesh) = node["mesh"].as_u64() else {
                continue;
            };
            let translation: [f64; 3] =
                std::array::from_fn(|axis| node["translation"][axis].as_f64().unwrap_or(0.0));
            for primitive in json["meshes"][mesh as usize]["primitives"]
                .as_array()
                .unwrap()
            {
                let accessor = &json["accessors"]
                    [primitive["attributes"]["POSITION"].as_u64().unwrap() as usize];
                let view = &json["bufferViews"][accessor["bufferView"].as_u64().unwrap() as usize];
                let start = (view["byteOffset"].as_u64().unwrap_or(0)
                    + accessor["byteOffset"].as_u64().unwrap_or(0))
                    as usize;
                let stride = view["byteStride"].as_u64().unwrap_or(12) as usize;
                for vertex in 0..accessor["count"].as_u64().unwrap() as usize {
                    let at = start + vertex * stride;
                    let y_up: [f64; 3] = std::array::from_fn(|axis| {
                        let component = bin[at + 4 * axis..at + 4 * axis + 4].try_into().unwrap();
                        f64::from(f32::from_le_bytes(component)) + translation[axis]
                    });
                    // 3D Tiles runtimes turn y-up glTF content into the z-up tile frame
                    vertices.push([y_up[0], -y_up[2], y_up[1]]);
                }
            }
        }
    }

    async fn tiled_box_centers(far_box_x_metres: f64) -> ([[f64; 3]; 2], [f64; 16]) {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("boxes.ifc");
        std::fs::write(&input, two_boxes_ifc(far_box_x_metres)).unwrap();
        let mut job = dxf_job(&input, None);
        job.placement = ModelPlacement::default();
        let asset_dir = dir.path().join("asset");
        let tiled_dir = asset_dir.clone();
        // the element store calls tokio's Handle::block_on, which panics on a runtime worker thread
        tokio::task::spawn_blocking(move || tile(&AssetType::Model, &job, &run_into(&tiled_dir)))
            .await
            .unwrap()
            .unwrap();

        let tileset: serde_json::Value =
            serde_json::from_slice(&std::fs::read(asset_dir.join("tileset.json")).unwrap())
                .unwrap();
        let root: [f64; 16] =
            std::array::from_fn(|index| tileset["root"]["transform"][index].as_f64().unwrap());
        let mut vertices = Vec::new();
        push_leaf_vertices_in_the_tile_frame(&tileset["root"], &asset_dir, &mut vertices);
        let center_of = |is_far_box: bool| {
            let mut bounds = tiletopia_core::bounding_volume::Aabb::empty();
            for vertex in &vertices {
                if (distance_between([0.0; 3], *vertex) > far_box_x_metres / 2.0) == is_far_box {
                    bounds.expand_point(*vertex);
                }
            }
            bounds.center()
        };
        ([center_of(false), center_of(true)], root)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn boxes_twenty_kilometres_apart_land_at_their_map_coordinates() {
        let far_box_x_metres = 20_000.0;

        let (centers, root) = tiled_box_centers(far_box_x_metres).await;

        for (center, local) in centers.into_iter().zip(box_local_centers(far_box_x_metres)) {
            assert_within_placement_tolerance(center, &root, local);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn boxes_twenty_metres_apart_keep_their_ifc_coordinates_in_one_flat_frame() {
        let far_box_x_metres = 20.0;

        let (centers, root) = tiled_box_centers(far_box_x_metres).await;

        for (center, local) in centers.into_iter().zip(box_local_centers(far_box_x_metres)) {
            assert!(
                distance_between(center, local) < CONTENT_TOLERANCE_METRES,
                "the box at {local:?} is at {center:?} in the tile frame"
            );
            assert_within_placement_tolerance(center, &root, local);
        }
    }

    const FAR_BOX_GLOBAL_ID: &str = "0003";
    const FAR_STOREY_GLOBAL_ID: &str = "0004";

    #[test]
    fn merged_models_past_the_budget_in_textures_alone_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        // png cannot shrink this noise, so the texture outweighs the triangle
        let noise = image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb(
                (x * 64 + y + 1).wrapping_mul(2_654_435_761).to_be_bytes()[..3]
                    .try_into()
                    .unwrap(),
            )
        });
        let texture = dir.path().join("wall.png");
        noise.save(&texture).unwrap();
        std::fs::write(
            dir.path().join("wall.mtl"),
            "newmtl wall\nmap_Kd wall.png\n",
        )
        .unwrap();
        for name in ["first.obj", "second.obj"] {
            std::fs::write(
                dir.path().join(name),
                "mtllib wall.mtl\nusemtl wall\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nf 1/1 2/2 3/3\n",
            )
            .unwrap();
        }
        let list = dir.path().join(MERGED_FILES_LIST);
        std::fs::write(&list, r#"["first.obj", "second.obj"]"#).unwrap();
        let job = dxf_job(&list, None);
        let texture_bytes = texture.metadata().unwrap().len();

        assert_eq!(
            read_model(&job, None, texture_bytes * 3)
                .unwrap()
                .meshes
                .len(),
            2
        );
        let refusal = read_model(&job, None, texture_bytes * 2 - 1).err().unwrap();
        assert!(
            matches!(&refusal, IngestError::TooLarge(reason) if reason.contains("second.obj")),
            "{refusal}"
        );
    }

    fn unplaced_job_reading(dir: &Path, ifc: &str) -> JobRecord {
        let input = dir.join("boxes.ifc");
        std::fs::write(&input, ifc).unwrap();
        let mut job = dxf_job(&input, None);
        job.placement = ModelPlacement::default();
        job
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_section_through_a_box_twenty_kilometres_out_lands_on_the_tiled_box() {
        let far_box_x_metres = 20_000.0;
        let ([_, tiled_far_box], _) = tiled_box_centers(far_box_x_metres).await;
        let dir = tempfile::tempdir().unwrap();
        let job = unplaced_job_reading(dir.path(), &two_boxes_ifc(far_box_x_metres));

        let mut meshes =
            crate::dxf_export::TilesetMeshes::open(&job, "ifc", JOB_BUDGET_BYTES).unwrap();
        let section = crate::section::section_of_batches(&mut meshes, usize::MAX, |batch| {
            tiletopia_ingest::mesh_section::section_of(
                batch,
                tiletopia_ingest::mesh_section::Axis::Z,
                tiled_far_box[2],
            )
        })
        .unwrap();

        let far_box_rings: Vec<&tiletopia_ingest::mesh_section::Ring> = section
            .polygons
            .iter()
            .filter(|polygon| polygon.element_id == FAR_BOX_GLOBAL_ID)
            .flat_map(|polygon| &polygon.rings)
            .collect();
        assert_eq!(far_box_rings.len(), 1, "{:?}", section.polygons);
        let mut cut_bounds = tiletopia_core::bounding_volume::Aabb::empty();
        for point in far_box_rings[0] {
            cut_bounds.expand_point(*point);
        }
        let cut_center = cut_bounds.center();
        for axis in 0..2 {
            assert!(
                (cut_center[axis] - tiled_far_box[axis]).abs() < LEAST_PLACEMENT_TOLERANCE_METRES,
                "the cut is centred on {cut_center:?} and the tiled box on {tiled_far_box:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_section_read_in_batches_is_in_the_frame_the_batches_were_tiled_in() {
        let far_box_x_metres = 20.0;
        let dir = tempfile::tempdir().unwrap();
        let job = unplaced_job_reading(dir.path(), &two_boxes_ifc(far_box_x_metres));
        let batch_bytes = crate::dxf_export::tests::one_element_bytes(&job);
        let asset_dir = dir.path().join("asset");
        let tiled_dir = asset_dir.clone();
        let tiled_job = job.clone();
        // the element store calls tokio's Handle::block_on, which panics on a runtime worker thread
        tokio::task::spawn_blocking(move || {
            let source = std::fs::read(&tiled_job.input_path).unwrap();
            tile_ifc(
                &tiled_job,
                &source,
                true,
                batch_bytes,
                &run_into(&tiled_dir),
            )
        })
        .await
        .unwrap()
        .unwrap();
        let tileset: serde_json::Value =
            serde_json::from_slice(&std::fs::read(asset_dir.join("tileset.json")).unwrap())
                .unwrap();
        let root: [f64; 16] =
            std::array::from_fn(|index| tileset["root"]["transform"][index].as_f64().unwrap());

        let mut meshes = crate::dxf_export::TilesetMeshes::open(&job, "ifc", batch_bytes).unwrap();
        let section = crate::section::section_of_batches(&mut meshes, usize::MAX, |batch| {
            tiletopia_ingest::mesh_section::section_of(
                batch,
                tiletopia_ingest::mesh_section::Axis::Z,
                BOX_HALF_HEIGHT_METRES,
            )
        })
        .unwrap();

        assert_eq!(section.polygons.len(), 2);
        for (polygon, local) in section
            .polygons
            .iter()
            .zip(box_local_centers(far_box_x_metres))
        {
            let mut bounds = tiletopia_core::bounding_volume::Aabb::empty();
            for point in &polygon.rings[0] {
                bounds.expand_point(*point);
            }
            assert_within_placement_tolerance(bounds.center(), &root, local);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_storey_twenty_kilometres_out_gets_the_height_its_meshes_are_placed_at() {
        let dir = tempfile::tempdir().unwrap();
        let ifc = two_boxes_ifc(20_000.0).replace(
            "ENDSEC;\nEND-ISO",
            &format!(
                "#70=IFCBUILDINGSTOREY('{FAR_STOREY_GLOBAL_ID}',$,'FarLevel',$,$,#52,$,$,.ELEMENT.,0.);\n\
                 ENDSEC;\nEND-ISO"
            ),
        );
        let job = unplaced_job_reading(dir.path(), &ifc);
        let asset_dir = dir.path().join("asset");
        let tiled_dir = asset_dir.clone();
        // the element store calls tokio's Handle::block_on, which panics on a runtime worker thread
        tokio::task::spawn_blocking(move || {
            tile(&AssetType::Model, &job, &run_into(&tiled_dir))
                .and_then(|_| Ok(element_store::finish_build(&tiled_dir, true)?))
        })
        .await
        .unwrap()
        .unwrap();

        let mut store = element_store::open_store(&asset_dir)
            .await
            .unwrap()
            .expect("an element store");
        let storey = element_store::get_element(&mut store, FAR_STOREY_GLOBAL_ID)
            .await
            .unwrap()
            .expect("the storey");
        // the flat frame puts a storey 20 km from the map origin 31 m above its OrthogonalHeight
        let base_height = storey.base_height.expect("a base height");
        assert!(
            (base_height - BOXES_HEIGHT).abs() < LEAST_PLACEMENT_TOLERANCE_METRES,
            "{base_height}"
        );
    }

    type StoredShape = (Option<String>, Option<f64>);

    async fn stored_shapes(asset_dir: &Path) -> HashMap<String, StoredShape> {
        let mut store = element_store::open_store(asset_dir)
            .await
            .unwrap()
            .expect("an element store");
        sqlx::query_as::<_, (String, Option<String>, Option<f64>)>(
            "SELECT global_id, mesh_hash, cubic_metres FROM elements",
        )
        .fetch_all(&mut store)
        .await
        .unwrap()
        .into_iter()
        .map(|(global_id, hash, cubic_metres)| (global_id, (hash, cubic_metres)))
        .collect()
    }

    async fn middle_of_the_top_of_0002(asset_dir: &Path) -> [f64; 3] {
        use tiletopia_ingest::mesh_snap::{SnapMode, SnapRequest};
        let mut store = element_store::open_store(asset_dir)
            .await
            .unwrap()
            .expect("an element store");
        let mesh = element_store::load_snap_mesh(&mut store, "0002")
            .await
            .unwrap()
            .expect("a mesh");
        let to_ecef = model_to_ecef(element_store::model_origin(&mut store).await.unwrap());
        // the frames of the three tilings differ by a turn around up, and this point is on that axis
        let above = [0.0, 0.0, 100.0];
        let snap = mesh
            .snap(&SnapRequest {
                mode: SnapMode::Center,
                test_point: above,
                close_point: above,
                world_to_view: None,
                aperture: None,
            })
            .expect("a snap");
        std::array::from_fn(|row| {
            to_ecef[12 + row]
                + (0..3)
                    .map(|column| to_ecef[4 * column + row] * snap.point[column])
                    .sum::<f64>()
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_read_batches_and_pieces_store_each_element_alike() {
        let dir = tempfile::tempdir().unwrap();
        let job = unplaced_job_reading(dir.path(), &two_boxes_ifc(20.0));
        let source = std::fs::read(&job.input_path).unwrap();
        let one_element_bytes =
            tiletopia_ingest::ifc_reader::read(Path::new(&job.input_path), u64::MAX)
                .unwrap()
                .iter()
                .map(tiletopia_ingest::ifc_reader::bytes_held_by_mesh)
                .max()
                .unwrap();
        let asset_dirs = ["one-read", "batches", "pieces"].map(|name| dir.path().join(name));
        let tiled_dirs = asset_dirs.clone();
        // the element store calls tokio's Handle::block_on, which panics on a runtime worker thread
        tokio::task::spawn_blocking(move || {
            let [one_read, batches, pieces] = tiled_dirs.each_ref().map(|dir| run_into(dir));
            tile_ifc(&job, &source, true, JOB_BUDGET_BYTES, &one_read)?;
            tile_ifc(&job, &source, true, one_element_bytes, &batches)?;
            tile_ifc_in_pieces(&job, source, 2, true, &pieces)?;
            for asset_dir in &tiled_dirs {
                element_store::finish_build(asset_dir, true)?;
            }
            Ok::<(), AssetFailure>(())
        })
        .await
        .unwrap()
        .unwrap();

        let batches = asset_dirs[1].join(tiletopia_core::mesh_tiler::MESH_BATCH_DIRECTORY);
        assert!(batches.join("1").join("tileset.json").is_file());
        let pieces_tileset: serde_json::Value =
            serde_json::from_slice(&std::fs::read(asset_dirs[2].join("tileset.json")).unwrap())
                .unwrap();
        let piece_uris: Vec<&str> = pieces_tileset["root"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["content"]["uri"].as_str().unwrap())
            .collect();
        assert_eq!(piece_uris.len(), 2, "{piece_uris:?}");
        for uri in piece_uris {
            assert!(uri.starts_with(IFC_PIECE_DIRECTORY), "{uri}");
            assert!(asset_dirs[2].join(uri).is_file(), "{uri}");
        }
        assert!(!asset_dirs[2].join(IFC_SPLIT_DIRECTORY).exists());

        let one_read = stored_shapes(&asset_dirs[0]).await;
        for (global_id, box_cubic_metres) in [("0002", 6.0), ("0003", 24.0)] {
            let (hash, cubic_metres) = &one_read[global_id];
            assert!(hash.is_some(), "{one_read:?}");
            let cubic_metres = cubic_metres.expect("a closed box has a volume");
            assert!(
                (cubic_metres - box_cubic_metres).abs() < 1e-6,
                "{one_read:?}"
            );
        }
        assert_eq!(one_read["0001"], (None, None));
        assert_eq!(stored_shapes(&asset_dirs[1]).await, one_read);
        assert_eq!(stored_shapes(&asset_dirs[2]).await, one_read);

        let one_read = middle_of_the_top_of_0002(&asset_dirs[0]).await;
        for asset_dir in &asset_dirs[1..] {
            let middle = middle_of_the_top_of_0002(asset_dir).await;
            for axis in 0..3 {
                assert!(
                    (middle[axis] - one_read[axis]).abs() < LEAST_PLACEMENT_TOLERANCE_METRES,
                    "{middle:?} {one_read:?}"
                );
            }
        }
    }

    #[test]
    fn a_piece_wave_fits_the_task_memory_and_runs_as_many_pieces_as_fit() {
        const MEBIBYTE: u64 = 1024 * 1024;
        let cases: [(&[u64], Vec<std::ops::Range<usize>>); 3] = [
            (&[32 * MEBIBYTE; 4], vec![0..3, 3..4]),
            (&[MEBIBYTE; 8], vec![0..4, 4..8]),
            (&[200 * MEBIBYTE, MEBIBYTE], vec![0..1, 1..2]),
        ];
        for (piece_bytes, expected) in cases {
            let waves = piece_waves(piece_bytes, 4, TASK_MEMORY_BYTES);
            let ranges: Vec<std::ops::Range<usize>> =
                waves.iter().map(|wave| wave.pieces.clone()).collect();
            assert_eq!(ranges, expected, "{piece_bytes:?}");
            for wave in &waves {
                let peak: u64 = piece_bytes[wave.pieces.clone()]
                    .iter()
                    .map(|bytes| bytes * MODEL_PEAK_PER_SOURCE_BYTE)
                    .sum();
                assert!(
                    peak <= TASK_MEMORY_BYTES || wave.pieces.len() == 1,
                    "{piece_bytes:?}"
                );
                assert!(
                    wave.pieces.len() as u64 * wave.mesh_bytes_per_piece <= JOB_BUDGET_BYTES,
                    "{piece_bytes:?}"
                );
            }
        }
    }

    #[test]
    fn txt_goes_to_neither_tiler() {
        let error = tiler_for("txt").unwrap_err();
        assert!(error.contains("txt"), "{error}");
        assert!(error.contains("native tiler"), "{error}");
        assert!(error.contains("external one"), "{error}");
    }

    const UTM_32_NORTH_EPSG: u16 = 32632;
    const UTM_32_NORTH_UPLOAD_CRS: &str = "EPSG:32632";
    const UTM_33_NORTH_UPLOAD_CRS: &str = "EPSG:32633";
    const LAS_GEO_KEY_DIRECTORY_RECORD_ID: u16 = 34735;
    const PROJECTED_CRS_GEO_KEY: u16 = 3072;
    // UTM 32N (500000, 0) sits exactly on 9 degrees east at the equator
    const FIXTURE_ORIGIN_EASTING: f64 = 500_000.0;
    const FIXTURE_ORIGIN_LONGITUDE: f64 = 9.0;
    // every fixture point is within 11.4 m of the origin: 5 m east or west, 10 m north, 2 m up
    const FIXTURE_CENTER_TOLERANCE_METRES: f64 = 12.0;
    const FIXTURE_FILE_NAME: &str = "scan.las";
    const STORED_POSITION_TOLERANCE_METRES: f64 = 0.01;

    fn geo_key_directory(epsg: u16) -> Vec<u8> {
        [1, 1, 0, 1, PROJECTED_CRS_GEO_KEY, 0, 1, epsg]
            .iter()
            .flat_map(|value: &u16| value.to_le_bytes())
            .collect()
    }

    fn write_fixture_las(path: &Path, epsg: Option<u16>) {
        let mut builder = las::Builder::new(Default::default()).unwrap();
        builder.version = las::Version::new(1, 2);
        let millimetres = |offset| las::Transform {
            scale: 0.001,
            offset,
        };
        builder.transforms = las::Vector {
            x: millimetres(FIXTURE_ORIGIN_EASTING),
            y: millimetres(0.0),
            z: millimetres(0.0),
        };
        if let Some(epsg) = epsg {
            builder.vlrs.push(las::Vlr {
                user_id: "LASF_Projection".to_string(),
                record_id: LAS_GEO_KEY_DIRECTORY_RECORD_ID,
                description: String::new(),
                data: geo_key_directory(epsg),
            });
        }
        let mut writer = las::Writer::from_path(path, builder.into_header().unwrap()).unwrap();
        for east in -5..=5 {
            for north in 0..=10 {
                writer
                    .write_point(las::Point {
                        x: FIXTURE_ORIGIN_EASTING + f64::from(east),
                        y: f64::from(north),
                        z: f64::from(north % 3),
                        ..Default::default()
                    })
                    .unwrap();
            }
        }
        writer.close().unwrap();
    }

    fn placed_by_crs(crs: Option<&str>) -> ModelPlacement {
        ModelPlacement {
            crs: crs.map(str::to_string),
            ..Default::default()
        }
    }

    fn tile_fixture(dir: &Path, epsg: Option<u16>, upload_crs: Option<&str>) -> PathBuf {
        let input = dir.join(FIXTURE_FILE_NAME);
        write_fixture_las(&input, epsg);
        let asset_dir = dir.join("asset");
        let placement = placed_by_crs(upload_crs);
        tile_point_cloud(
            &[input],
            &placement,
            PointCompression::None,
            &run_into(&asset_dir),
        )
        .unwrap();
        asset_dir
    }

    fn tile_fixture_root_box_center(epsg: Option<u16>, upload_crs: Option<&str>) -> [f64; 3] {
        let dir = tempfile::tempdir().unwrap();
        let asset_dir = tile_fixture(dir.path(), epsg, upload_crs);

        let json = std::fs::read_to_string(asset_dir.join("tileset.json")).unwrap();
        let tileset: tiletopia_core::Tileset = serde_json::from_str(&json).unwrap();
        let tiletopia_core::BoundingVolume::Box { r#box } = tileset.root.bounding_volume else {
            panic!("point cloud root is not a box");
        };
        [r#box[0], r#box[1], r#box[2]]
    }

    fn assert_at_fixture_earth_location(center: [f64; 3]) {
        let expected = tiletopia_core::spatial::geodetic_to_ecef(
            0.0,
            FIXTURE_ORIGIN_LONGITUDE.to_radians(),
            0.0,
        );
        for axis in 0..3 {
            assert!(
                (center[axis] - expected[axis]).abs() < FIXTURE_CENTER_TOLERANCE_METRES,
                "root box center {center:?}, expected near {expected:?}"
            );
        }
    }

    #[test]
    fn projected_point_cloud_is_tiled_at_its_earth_location() {
        assert_at_fixture_earth_location(tile_fixture_root_box_center(
            Some(UTM_32_NORTH_EPSG),
            None,
        ));
    }

    #[test]
    fn point_cloud_without_a_geo_key_is_placed_by_the_upload_crs() {
        assert_at_fixture_earth_location(tile_fixture_root_box_center(
            None,
            Some(UTM_32_NORTH_UPLOAD_CRS),
        ));
    }

    #[test]
    fn point_cloud_geo_key_wins_over_the_upload_crs() {
        assert_at_fixture_earth_location(tile_fixture_root_box_center(
            Some(UTM_32_NORTH_EPSG),
            Some(UTM_33_NORTH_UPLOAD_CRS),
        ));
    }

    #[test]
    fn a_point_cloud_crs_that_is_no_definition_fails_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join(FIXTURE_FILE_NAME);
        write_fixture_las(&input, None);
        let placement = placed_by_crs(Some("utm32"));
        let error = tile_point_cloud(
            &[input],
            &placement,
            PointCompression::None,
            &run_into(dir.path()),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("utm32"), "{error}");
    }

    #[test]
    fn point_cloud_tile_positions_are_earth_positions() {
        let dir = tempfile::tempdir().unwrap();
        let asset_dir = tile_fixture(dir.path(), Some(UTM_32_NORTH_EPSG), None);
        let tile = std::fs::read(asset_dir.join("tiles/root.glb")).unwrap();
        let glb = gltf::Glb::from_slice(&tile).unwrap();
        let document: serde_json::Value = serde_json::from_slice(&glb.json).unwrap();
        let matrix: [f64; 16] =
            serde_json::from_value(document["nodes"][0]["matrix"].clone()).unwrap();
        // 3d tiles turns y up gltf content to z up
        let origin = [matrix[12], -matrix[14], matrix[13]];
        let attributes = &document["meshes"][0]["primitives"][0]["attributes"];
        let accessor = &document["accessors"][attributes["POSITION"].as_u64().unwrap() as usize];
        let point_count = accessor["count"].as_u64().unwrap() as usize;
        let view = &document["bufferViews"][accessor["bufferView"].as_u64().unwrap() as usize];
        let start = view["byteOffset"].as_u64().unwrap() as usize;
        let length = view["byteLength"].as_u64().unwrap() as usize;
        let positions = &glb.bin.as_ref().unwrap()[start..start + length];

        let scan = tiletopia_ingest::read_located_point_cloud(
            &dir.path().join(FIXTURE_FILE_NAME),
            None,
            JOB_BUDGET_BYTES,
        )
        .unwrap();
        let earth_positions: Vec<[f64; 3]> = scan
            .cloud
            .points()
            .iter()
            .map(|point| scan.earth_position(point).unwrap())
            .collect();
        assert_eq!(point_count, earth_positions.len());
        let offsets: Vec<f64> = positions
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f64::from(f32::from_le_bytes(*bytes)))
            .collect();
        for offset in offsets.as_chunks::<3>().0 {
            let absolute = [
                origin[0] + offset[0],
                origin[1] + offset[1],
                origin[2] + offset[2],
            ];
            let nearest = earth_positions
                .iter()
                .map(|[x, y, z]| {
                    ((x - absolute[0]).powi(2)
                        + (y - absolute[1]).powi(2)
                        + (z - absolute[2]).powi(2))
                    .sqrt()
                })
                .fold(f64::INFINITY, f64::min);
            assert!(
                nearest < STORED_POSITION_TOLERANCE_METRES,
                "{absolute:?} is {nearest} m from the nearest fixture point"
            );
        }
    }

    #[test]
    fn point_cloud_without_a_crs_fails_naming_the_crs_field() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join(FIXTURE_FILE_NAME);
        write_fixture_las(&input, None);
        let asset_dir = dir.path().join("asset");

        let error = tile_point_cloud(
            &[input],
            &placed_by_crs(None),
            PointCompression::None,
            &run_into(&asset_dir),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("upload it with crs"), "{error}");
        assert!(!asset_dir.join("tileset.json").exists());
    }

    #[test]
    fn point_cloud_over_the_job_budget_is_refused_from_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("scan.ply");
        // a third of 1 GiB is 357,913,941 bytes, and a PLY point takes 58
        std::fs::write(
            &input,
            "ply\nformat ascii 1.0\nelement vertex 6170931\nproperty float x\n\
             property float y\nproperty float z\nend_header\n",
        )
        .unwrap();

        let error = tile_point_cloud(
            &[input],
            &placed_by_crs(Some(UTM_32_NORTH_UPLOAD_CRS)),
            PointCompression::None,
            &run_into(dir.path()),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("6170931 points"), "{error}");
        assert!(error.contains("at most 6170930"), "{error}");
    }

    const SPLAT_PLY_PROPERTIES: [&str; 14] = [
        "x", "y", "z", "f_dc_0", "f_dc_1", "f_dc_2", "opacity", "scale_0", "scale_1", "scale_2",
        "rot_0", "rot_1", "rot_2", "rot_3",
    ];

    fn write_splat_ply(path: &Path) {
        let mut bytes = format!(
            "ply\nformat binary_little_endian 1.0\nelement vertex 3\n{}end_header\n",
            SPLAT_PLY_PROPERTIES
                .map(|name| format!("property float {name}\n"))
                .concat()
        )
        .into_bytes();
        for splat in 0..3 {
            let offset = splat as f32;
            let row = [
                offset,
                2.0 * offset,
                -offset,
                0.1,
                0.2,
                0.3,
                1.0,
                -3.0,
                -3.0,
                -3.0,
                1.0,
                0.0,
                0.0,
                0.0,
            ];
            for value in row {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn an_ordinary_ply_goes_to_the_point_cloud_tiler() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("scan.ply");
        std::fs::write(
            &input,
            "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\n\
             property float z\nproperty uchar red\nproperty uchar green\nproperty uchar blue\n\
             end_header\n1 2 3 255 0 0\n4 5 6 0 255 0\n7 8 9 0 0 255\n",
        )
        .unwrap();
        let asset_dir = dir.path().join("asset");

        tile_point_cloud_upload(
            &input,
            &geocentric_placement(),
            PointCompression::None,
            &run_into(&asset_dir),
        )
        .unwrap();

        assert!(asset_dir.join("tiles/root.glb").exists());
        let tileset = std::fs::read_to_string(asset_dir.join("tileset.json")).unwrap();
        assert!(!tileset.contains("KHR_gaussian_splatting"), "{tileset}");
    }

    #[test]
    fn a_splat_ply_goes_to_the_splat_tiler_at_its_placement() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("capture.ply");
        write_splat_ply(&input);
        let asset_dir = dir.path().join("asset");
        let placement = ModelPlacement {
            longitude: Some(10.0),
            latitude: Some(20.0),
            ..Default::default()
        };

        tile_point_cloud_upload(
            &input,
            &placement,
            PointCompression::None,
            &run_into(&asset_dir),
        )
        .unwrap();

        assert!(asset_dir.join("tiles/root.glb").exists());
        let tileset: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(asset_dir.join("tileset.json")).unwrap())
                .unwrap();
        assert_eq!(
            tileset["extensions"]["3DTILES_content_gltf"]["extensionsRequired"],
            serde_json::json!([
                "KHR_gaussian_splatting",
                "KHR_gaussian_splatting_compression_spz_2"
            ])
        );
        let transform: Vec<f64> =
            serde_json::from_value(tileset["root"]["transform"].clone()).unwrap();
        let expected = tiletopia_core::spatial::enu_to_ecef_matrix(
            20f64.to_radians(),
            10f64.to_radians(),
            0.0,
        );
        assert_eq!(transform, expected.to_vec());
    }

    #[test]
    fn a_splat_ply_without_longitude_and_latitude_fails_naming_them() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("capture.ply");
        write_splat_ply(&input);
        let placement = ModelPlacement {
            crs: Some(UTM_32_NORTH_UPLOAD_CRS.to_string()),
            ..Default::default()
        };

        let error = tile_point_cloud_upload(
            &input,
            &placement,
            PointCompression::None,
            &run_into(dir.path()),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("longitude and latitude"), "{error}");
    }
}
