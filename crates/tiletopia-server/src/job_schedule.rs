use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use jiff::Timestamp;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::building_jobs::BUILDINGS_FORMAT;
use crate::db::QueuedJob;
use crate::elevation::{BUILD_BUDGET_BYTES, CONCURRENT_BUILDS, JOB_BUDGET_BYTES};
use crate::image_periods::MOST_DOWNLOADS_AT_ONCE;
use crate::job_queue::is_op;
use crate::raster_ops::MOST_OPS_AT_ONCE;
use crate::raw_scenes::SCENE_FORMAT;

pub const MEMORY_LIMIT_VAR: &str = "TILETOPIA_MEMORY_LIMIT_MIB";
const BYTES_PER_MEBIBYTE: u64 = 1024 * 1024;
const DEFAULT_MEMORY_LIMIT_MEBIBYTES: u64 = 2048;
// a KTX2 capture mesh takes 548 MiB beside the memory of the builds and of another owner's job
const LEAST_MEMORY_LIMIT_MEBIBYTES: u64 = 1600;

pub fn tiling_memory_from_env() -> Result<u64, String> {
    tiling_memory(crate::tile_cache::setting_text(MEMORY_LIMIT_VAR).as_deref())
}

fn tiling_memory(raw: Option<&str>) -> Result<u64, String> {
    let mebibytes = match raw {
        None => DEFAULT_MEMORY_LIMIT_MEBIBYTES,
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|mebibytes| {
                (LEAST_MEMORY_LIMIT_MEBIBYTES..=u64::MAX / BYTES_PER_MEBIBYTE).contains(mebibytes)
            })
            .ok_or_else(|| {
                format!(
                    "{MEMORY_LIMIT_VAR} is {raw:?}, expected a whole number of mebibytes of at least {LEAST_MEMORY_LIMIT_MEBIBYTES}"
                )
            })?,
    };
    Ok(mebibytes * BYTES_PER_MEBIBYTE - CONCURRENT_BUILDS as u64 * BUILD_BUDGET_BYTES)
}

// glibc raises both thresholds to twice the largest buffer freed, and then keeps up to 64 MiB in every thread's arena
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn return_large_buffers_when_freed() {
    const LARGE_BUFFER_BYTES: libc::c_int = 1024 * 1024;
    for threshold in [libc::M_MMAP_THRESHOLD, libc::M_TRIM_THRESHOLD] {
        // safe: mallopt takes the allocator's own lock
        if unsafe { libc::mallopt(threshold, LARGE_BUFFER_BYTES) } == 0 {
            tracing::warn!(
                "mallopt refused parameter {threshold}, freed buffers can stay in memory"
            );
        }
    }
}

type Owner = Option<String>;

struct RunningJob {
    asset_id: Uuid,
    owner: Owner,
    memory_bytes: u64,
    started_at: Timestamp,
    is_raster_op: bool,
    is_download: bool,
    is_scene: bool,
    // such an op loses nothing when it gives way, so it can do so again
    saves_parts: bool,
    has_given_way: bool,
    cancellation: CancellationToken,
    stop: CancellationToken,
}

#[derive(Default)]
struct ScheduleState {
    running: HashMap<Uuid, RunningJob>,
    last_turn_of_owner: HashMap<Owner, u64>,
    turns: u64,
    jobs_waiting_for_memory: usize,
}

impl ScheduleState {
    fn memory_in_use(&self) -> u64 {
        self.running.values().map(|job| job.memory_bytes).sum()
    }

    fn tiling_jobs(&self) -> usize {
        self.running
            .values()
            .filter(|job| job.memory_bytes > 0)
            .count()
    }

    fn raster_ops(&self) -> usize {
        self.running.values().filter(|job| job.is_raster_op).count()
    }

    fn has_download_slot(&self, owner: &Owner) -> bool {
        let downloads = || self.running.values().filter(|job| job.is_download);
        downloads().count() < MOST_DOWNLOADS_AT_ONCE && downloads().all(|job| job.owner != *owner)
    }

    fn tiling_jobs_of(&self, owner: &Owner) -> usize {
        self.running
            .values()
            .filter(|job| job.memory_bytes > 0 && job.owner == *owner)
            .count()
    }

    fn finds_buildings_for(&self, owner: &Owner) -> bool {
        self.running
            .values()
            .any(|job| job.saves_parts && job.owner == *owner)
    }

    fn take_turn(&mut self, owner: Owner) {
        self.turns += 1;
        self.last_turn_of_owner.insert(owner, self.turns);
    }
}

struct WaitingJob {
    owner: Owner,
    since: Timestamp,
    memory_bytes: u64,
    is_raster_op: bool,
}

pub(crate) struct JobSchedule {
    tiling_memory_bytes: u64,
    most_tiling_jobs: usize,
    state: Mutex<ScheduleState>,
    memory_freed: Notify,
    pub(crate) changed: Notify,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct JobMemory {
    pub(crate) least_bytes: u64,
    pub(crate) most_bytes: u64,
}

impl JobMemory {
    pub(crate) fn fixed(bytes: u64) -> Self {
        Self {
            least_bytes: bytes,
            most_bytes: bytes,
        }
    }
}

pub(crate) enum Admission {
    Started { place: JobPlace, memory_bytes: u64 },
    OtherOwnersMayStart,
    WaitsForOpSlot,
    WaitsForMemory,
}

fn needs_op_slot(queued: &QueuedJob, memory: JobMemory) -> bool {
    // images are computed with memory, and downloaded without
    is_op(&queued.job) && memory.most_bytes > 0
}

pub(crate) struct QueuePass<'a> {
    schedule: &'a Arc<JobSchedule>,
    freed_op_slot_is_taken: bool,
}

impl<'a> QueuePass<'a> {
    pub(crate) fn new(schedule: &'a Arc<JobSchedule>) -> Self {
        Self {
            schedule,
            freed_op_slot_is_taken: false,
        }
    }

    pub(crate) fn admit(&mut self, queued: &QueuedJob, memory: JobMemory) -> Admission {
        if self.freed_op_slot_is_taken && needs_op_slot(queued, memory) {
            return Admission::WaitsForOpSlot;
        }
        let admission = self.schedule.admit(queued, memory);
        // an op that gave way stops no other op, so no slot is freed for it
        if matches!(admission, Admission::WaitsForOpSlot) && !queued.has_given_way {
            self.freed_op_slot_is_taken = true;
        }
        admission
    }
}

pub(crate) struct JobPlace {
    schedule: Arc<JobSchedule>,
    job_id: Uuid,
    pub(crate) cancellation: CancellationToken,
    pub(crate) stop: CancellationToken,
}

impl Drop for JobPlace {
    fn drop(&mut self) {
        self.schedule.lock().running.remove(&self.job_id);
        self.schedule.memory_freed.notify_waiters();
        self.schedule.changed.notify_one();
    }
}

impl JobSchedule {
    pub(crate) fn new(tiling_memory_bytes: u64) -> Arc<Self> {
        let most_tiling_jobs = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1);
        Arc::new(Self {
            tiling_memory_bytes,
            most_tiling_jobs,
            state: Mutex::default(),
            memory_freed: Notify::new(),
            changed: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, ScheduleState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bytes_left_for_others(&self) -> u64 {
        JOB_BUDGET_BYTES.min(self.tiling_memory_bytes / 2)
    }

    pub(crate) fn most_bytes_of_a_job(&self) -> u64 {
        self.tiling_memory_bytes - self.bytes_left_for_others()
    }

    // the oldest job of every owner, the owner with the fewest running jobs and the longest wait first
    pub(crate) fn next_of_each_owner(&self, queued: Vec<QueuedJob>) -> Vec<QueuedJob> {
        let state = self.lock();
        let mut next: Vec<QueuedJob> = Vec::new();
        for candidate in queued {
            let asset_is_busy = state
                .running
                .values()
                .any(|job| job.asset_id == candidate.job.asset_id);
            let has_an_older_job = next.iter().any(|job| job.owner_id == candidate.owner_id);
            // it takes minutes, and the owner's later jobs do not wait behind a second one
            let waits_for_the_first = candidate.job.output_format == BUILDINGS_FORMAT
                && state.finds_buildings_for(&candidate.owner_id);
            if !asset_is_busy && !has_an_older_job && !waits_for_the_first {
                next.push(candidate);
            }
        }
        next.sort_by_key(|job| {
            (
                state.tiling_jobs_of(&job.owner_id),
                state.last_turn_of_owner.get(&job.owner_id).copied(),
                job.job.created_at,
            )
        });
        next
    }

    pub(crate) fn admit(self: &Arc<Self>, queued: &QueuedJob, memory: JobMemory) -> Admission {
        let mut state = self.lock();
        let is_scene = queued.job.output_format == SCENE_FORMAT;
        let is_raster_op = needs_op_slot(queued, memory);
        let is_download = is_op(&queued.job) && !is_raster_op;
        if is_download && !state.has_download_slot(&queued.owner_id) {
            return Admission::OtherOwnersMayStart;
        }
        // a scene takes minutes, and the other places of raster ops stay free for short ones
        if is_scene && state.running.values().any(|job| job.is_scene) {
            return Admission::OtherOwnersMayStart;
        }
        let free = self.tiling_memory_bytes - state.memory_in_use();
        let left_for_others = self.bytes_left_for_others();
        if memory.least_bytes > 0 {
            let has_no_room = memory.least_bytes > free
                || state.tiling_jobs() >= self.most_tiling_jobs
                || state.jobs_waiting_for_memory > 0;
            let has_no_op_slot = is_raster_op && state.raster_ops() >= MOST_OPS_AT_ONCE;
            let owner_is_tiling = state.tiling_jobs_of(&queued.owner_id) > 0;
            if owner_is_tiling
                && (has_no_room || has_no_op_slot || free - memory.least_bytes < left_for_others)
            {
                return Admission::OtherOwnersMayStart;
            }
            if has_no_room || has_no_op_slot {
                if state.jobs_waiting_for_memory == 0 && !queued.has_given_way {
                    self.stop_ops_for(
                        &mut state,
                        &WaitingJob {
                            owner: queued.owner_id.clone(),
                            since: queued.job.created_at,
                            memory_bytes: memory.least_bytes,
                            is_raster_op,
                        },
                    );
                }
                return match has_no_room {
                    true => Admission::WaitsForMemory,
                    false => Admission::WaitsForOpSlot,
                };
            }
        }
        let memory_bytes = free
            .saturating_sub(left_for_others)
            .clamp(memory.least_bytes, memory.most_bytes);
        state.take_turn(queued.owner_id.clone());
        let cancellation = CancellationToken::new();
        let stop = cancellation.child_token();
        state.running.insert(
            queued.job.id,
            RunningJob {
                asset_id: queued.job.asset_id,
                owner: queued.owner_id.clone(),
                memory_bytes,
                started_at: Timestamp::now(),
                is_raster_op,
                is_download,
                is_scene,
                saves_parts: queued.job.output_format == BUILDINGS_FORMAT,
                has_given_way: queued.has_given_way,
                cancellation: cancellation.clone(),
                stop: stop.clone(),
            },
        );
        Admission::Started {
            place: JobPlace {
                schedule: Arc::clone(self),
                job_id: queued.job.id,
                cancellation,
                stop,
            },
            memory_bytes,
        }
    }

    fn stop_ops_for(&self, state: &mut ScheduleState, waiting: &WaitingJob) {
        let owner_is_tiling = state.tiling_jobs_of(&waiting.owner) > 0;
        let must_give_way = |op: &RunningJob| {
            op.started_at < waiting.since && (!owner_is_tiling || op.owner == waiting.owner)
        };
        let mut ops: Vec<&RunningJob> = state
            .running
            .values()
            .filter(|job| job.is_raster_op && (job.saves_parts || !job.has_given_way))
            .filter(|op| op.stop.is_cancelled() || must_give_way(op))
            .collect();
        ops.sort_by_key(|op| {
            (
                !op.stop.is_cancelled(),
                Reverse(op.memory_bytes),
                Reverse(op.started_at),
            )
        });
        let mut free = self.tiling_memory_bytes - state.memory_in_use();
        let mut tiling_jobs = state.tiling_jobs();
        let mut raster_ops = state.raster_ops();
        let has_room = |free: u64, tiling_jobs: usize, raster_ops: usize| {
            free >= waiting.memory_bytes
                && tiling_jobs < self.most_tiling_jobs
                && (!waiting.is_raster_op || raster_ops < MOST_OPS_AT_ONCE)
        };
        let mut stopped = Vec::new();
        for op in ops {
            if has_room(free, tiling_jobs, raster_ops) {
                break;
            }
            free += op.memory_bytes;
            tiling_jobs -= 1;
            raster_ops -= 1;
            stopped.push((op.owner.clone(), op.stop.clone()));
        }
        if !has_room(free, tiling_jobs, raster_ops) {
            return;
        }
        for (owner, stop) in stopped {
            stop.cancel();
            state.take_turn(owner);
        }
    }

    // photo sets hold no memory while NodeODM works, so they ask for it once they have something to tile
    pub(crate) async fn take_memory(&self, place: &JobPlace, memory_bytes: u64) {
        let waiting = {
            let mut state = self.lock();
            state.jobs_waiting_for_memory += 1;
            WaitingJob {
                owner: state.running[&place.job_id].owner.clone(),
                since: Timestamp::now(),
                memory_bytes,
                is_raster_op: false,
            }
        };
        loop {
            let freed = self.memory_freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            {
                let mut state = self.lock();
                let is_free = self.tiling_memory_bytes - state.memory_in_use() >= memory_bytes;
                if is_free || place.cancellation.is_cancelled() {
                    state.jobs_waiting_for_memory -= 1;
                    if let Some(job) = state.running.get_mut(&place.job_id)
                        && is_free
                    {
                        job.memory_bytes = memory_bytes;
                    }
                    break;
                }
                self.stop_ops_for(&mut state, &waiting);
            }
            tokio::select! {
                () = freed => {}
                () = place.cancellation.cancelled() => {}
            }
        }
        self.changed.notify_one();
    }

    pub(crate) fn cancel_job(&self, job_id: Uuid) -> bool {
        let state = self.lock();
        let running = state.running.get(&job_id);
        if let Some(job) = running {
            job.cancellation.cancel();
        }
        running.is_some()
    }

    pub(crate) fn cancel_jobs_of_asset(&self, asset_id: Uuid) {
        for job in self.lock().running.values() {
            if job.asset_id == asset_id {
                job.cancellation.cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{JobRecord, JobStatus};
    use crate::image_periods::IMAGE_PERIOD_FORMAT;
    use crate::raster_ops::RASTER_OP_FORMAT;

    const MEBIBYTE: u64 = BYTES_PER_MEBIBYTE;

    fn queued(owner: &str, second: i64) -> QueuedJob {
        QueuedJob {
            job: JobRecord {
                id: Uuid::new_v4(),
                asset_id: Uuid::new_v4(),
                status: JobStatus::Queued,
                progress: 0.0,
                input_path: "input/scan.las".to_string(),
                output_format: "3dtiles".to_string(),
                created_at: jiff::Timestamp::from_second(second).unwrap(),
                started_at: None,
                completed_at: None,
                error: None,
                points_processed: 0,
                tiles_written: 0,
                placement: Default::default(),
                mesh_compression: Default::default(),
                texture_compression: Default::default(),
                photogrammetry_preset: Default::default(),
            },
            owner_id: Some(owner.to_string()),
            starts: 0,
            has_given_way: false,
        }
    }

    fn raster_op(owner: &str, second: i64) -> QueuedJob {
        let mut op = queued(owner, second);
        op.job.output_format = RASTER_OP_FORMAT.to_string();
        op
    }

    #[test]
    fn downloads_take_no_place_of_other_jobs_and_one_owner_has_one_at_a_time() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let images = |owner: &str| {
            let mut job = queued(owner, 0);
            job.job.output_format = IMAGE_PERIOD_FORMAT.to_string();
            job
        };
        let waits_for_a_slot = |job: &QueuedJob| {
            matches!(
                schedule.admit(job, mebibytes(0)),
                Admission::OtherOwnersMayStart
            )
        };
        let mut downloads = vec![started(schedule.admit(&images("a"), mebibytes(0)))];
        assert!(waits_for_a_slot(&images("a")));
        for owner in ["b", "c"] {
            downloads.push(started(schedule.admit(&images(owner), mebibytes(0))));
        }
        assert_eq!(downloads.len(), MOST_DOWNLOADS_AT_ONCE);
        assert!(waits_for_a_slot(&images("d")));

        let _whole_memory = started(schedule.admit(&queued("e", 0), mebibytes(100)));
        drop(downloads.pop());
        started(schedule.admit(&images("d"), mebibytes(0)));
        waits(&schedule, &images("d"), 10);
    }

    #[test]
    fn one_scene_runs_at_a_time_beside_short_ops() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let scene = |owner: &str| {
            let mut job = queued(owner, 0);
            job.job.output_format = SCENE_FORMAT.to_string();
            job
        };
        let first = started(schedule.admit(&scene("a"), mebibytes(10)));
        assert!(matches!(
            schedule.admit(&scene("b"), mebibytes(10)),
            Admission::OtherOwnersMayStart
        ));
        assert!(!first.stop.is_cancelled());
        let _op = started(schedule.admit(&raster_op("b", 0), mebibytes(10)));
        // a scene gives way to a job that has no room, as an op does
        waits(&schedule, &arriving_now(queued("c", 0)), 95);
        assert!(first.stop.is_cancelled());
        drop(first);
        started(schedule.admit(&scene("d"), mebibytes(10)));
    }

    fn arriving_now(mut job: QueuedJob) -> QueuedJob {
        // windows clocks tick every 100 ns, so two calls in a row can give one time
        job.job.created_at = Timestamp::now() + std::time::Duration::from_millis(1);
        job
    }

    fn mebibytes(count: u64) -> JobMemory {
        JobMemory::fixed(count * MEBIBYTE)
    }

    fn waits(schedule: &Arc<JobSchedule>, job: &QueuedJob, count: u64) {
        assert!(matches!(
            schedule.admit(job, mebibytes(count)),
            Admission::WaitsForMemory
        ));
    }

    fn started(admission: Admission) -> JobPlace {
        match admission {
            Admission::Started { place, .. } => place,
            _ => panic!("the job did not start"),
        }
    }

    #[test]
    fn the_memory_limit_leaves_out_the_two_build_slots() {
        assert_eq!(tiling_memory(None).unwrap() / MEBIBYTE, 1365);
        assert_eq!(
            tiling_memory(Some("4096")).unwrap() - tiling_memory(None).unwrap(),
            2048 * MEBIBYTE
        );
        for raw in ["1599", "lots", "-1", "99999999999999999999"] {
            let error = tiling_memory(Some(raw)).unwrap_err();
            assert!(error.contains(MEMORY_LIMIT_VAR), "{error}");
        }
    }

    #[test]
    fn the_largest_job_leaves_room_for_a_job_of_another_owner() {
        for memory_limit in [None, Some("1600")] {
            let schedule = JobSchedule::new(tiling_memory(memory_limit).unwrap());
            let largest = JobMemory::fixed(schedule.most_bytes_of_a_job());
            assert!(largest.most_bytes >= 548 * MEBIBYTE);
            let _large = started(schedule.admit(&queued("many", 0), largest));
            started(schedule.admit(&queued("one", 1), JobMemory::fixed(JOB_BUDGET_BYTES)));
        }
    }

    #[test]
    fn one_job_of_a_second_owner_runs_before_the_rest_of_a_long_queue() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let mut waiting: Vec<QueuedJob> = (0..50).map(|second| queued("many", second)).collect();
        waiting.push(queued("one", 1000));

        let first = schedule.next_of_each_owner(waiting.clone());
        assert_eq!(first[0].owner_id.as_deref(), Some("many"));
        let place = started(schedule.admit(&first[0], JobMemory::fixed(100 * MEBIBYTE)));
        waiting.retain(|job| job.job.id != first[0].job.id);

        let while_running = schedule.next_of_each_owner(waiting.clone());
        assert_eq!(while_running[0].owner_id.as_deref(), Some("one"));
        assert!(matches!(
            schedule.admit(&while_running[0], JobMemory::fixed(10 * MEBIBYTE)),
            Admission::WaitsForMemory
        ));
        drop(place);
        let after = schedule.next_of_each_owner(waiting);
        assert_eq!(after[0].owner_id.as_deref(), Some("one"));
        started(schedule.admit(&after[0], JobMemory::fixed(10 * MEBIBYTE)));
    }

    #[test]
    fn jobs_of_one_owner_leave_memory_for_the_next_owner() {
        let schedule = Arc::new(JobSchedule {
            most_tiling_jobs: 8,
            ..Arc::into_inner(JobSchedule::new(100 * MEBIBYTE)).unwrap()
        });
        let _first = started(schedule.admit(&queued("many", 0), JobMemory::fixed(30 * MEBIBYTE)));
        let _second = started(schedule.admit(&queued("many", 1), JobMemory::fixed(20 * MEBIBYTE)));
        assert!(matches!(
            schedule.admit(&queued("many", 2), JobMemory::fixed(10 * MEBIBYTE)),
            Admission::OtherOwnersMayStart
        ));
        let _other = started(schedule.admit(&queued("one", 3), JobMemory::fixed(50 * MEBIBYTE)));
        assert!(matches!(
            schedule.admit(&queued("third", 4), JobMemory::fixed(MEBIBYTE)),
            Admission::WaitsForMemory
        ));
    }

    #[test]
    fn a_job_that_can_use_more_memory_leaves_one_share_free() {
        let schedule = JobSchedule::new(4 * JOB_BUDGET_BYTES);
        let elastic = |most_bytes| JobMemory {
            least_bytes: JOB_BUDGET_BYTES,
            most_bytes,
        };
        let Admission::Started {
            place,
            memory_bytes,
        } = schedule.admit(&queued("first", 0), elastic(u64::MAX))
        else {
            panic!("the job did not start");
        };
        assert_eq!(memory_bytes, 3 * JOB_BUDGET_BYTES);
        let Admission::Started {
            place: _second,
            memory_bytes,
        } = schedule.admit(&queued("second", 1), elastic(u64::MAX))
        else {
            panic!("the job did not start");
        };
        assert_eq!(memory_bytes, JOB_BUDGET_BYTES);
        drop(place);
        let Admission::Started { memory_bytes, .. } =
            schedule.admit(&queued("third", 2), elastic(2 * JOB_BUDGET_BYTES))
        else {
            panic!("the job did not start");
        };
        assert_eq!(memory_bytes, 2 * JOB_BUDGET_BYTES);
    }

    #[test]
    fn a_second_job_of_a_busy_asset_waits_for_the_first() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let first = queued("owner", 0);
        let mut again = queued("owner", 1);
        again.job.asset_id = first.job.asset_id;
        let place = started(schedule.admit(&first, JobMemory::fixed(MEBIBYTE)));

        assert!(schedule.next_of_each_owner(vec![again.clone()]).is_empty());
        drop(place);
        assert_eq!(schedule.next_of_each_owner(vec![again]).len(), 1);
    }

    #[test]
    fn an_op_gives_way_to_a_later_job_of_another_owner_and_starts_again_after_it() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let mut op = raster_op("many", 1);
        let place = started(schedule.admit(&op, mebibytes(50)));
        drop(started(schedule.admit(&raster_op("one", 0), mebibytes(50))));
        let upload = arriving_now(queued("one", 0));

        waits(&schedule, &upload, 100);
        assert!(place.stop.is_cancelled());
        assert!(!place.cancellation.is_cancelled());
        waits(&schedule, &upload, 100);

        drop(place);
        op.has_given_way = true;
        let next = schedule.next_of_each_owner(vec![op, raster_op("many", 2), upload.clone()]);
        assert_eq!(next[0].job.id, upload.job.id);
        started(schedule.admit(&next[0], mebibytes(100)));
    }

    #[test]
    fn an_op_stopped_once_a_tiling_job_and_an_op_that_started_in_its_turn_are_not_stopped() {
        let mut stopped_before = raster_op("many", 0);
        stopped_before.has_given_way = true;
        for job in [stopped_before, queued("many", 0)] {
            let schedule = JobSchedule::new(100 * MEBIBYTE);
            let place = started(schedule.admit(&job, mebibytes(100)));
            waits(&schedule, &arriving_now(queued("one", 0)), 10);
            assert!(!place.stop.is_cancelled());
        }
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let waiting_already = arriving_now(raster_op("many", 0));
        std::thread::sleep(std::time::Duration::from_millis(5));
        let place = started(schedule.admit(&raster_op("one", 0), mebibytes(100)));
        waits(&schedule, &waiting_already, 10);
        assert!(!place.stop.is_cancelled());
    }

    fn buildings_job(owner: &str, second: i64) -> QueuedJob {
        let mut job = queued(owner, second);
        job.job.output_format = BUILDINGS_FORMAT.to_string();
        job
    }

    #[test]
    fn a_job_that_saves_its_parts_gives_way_each_time() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let mut job = buildings_job("many", 0);
        for _ in 0..3 {
            let place = started(schedule.admit(&job, mebibytes(100)));
            waits(&schedule, &arriving_now(queued("one", 0)), 10);
            assert!(place.stop.is_cancelled());
            assert!(!place.cancellation.is_cancelled());
            job.has_given_way = true;
        }
    }

    #[test]
    fn a_second_buildings_job_waits_and_the_owners_other_jobs_do_not() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let place = started(schedule.admit(&buildings_job("owner", 0), mebibytes(10)));
        let second = buildings_job("owner", 1);
        let slope = raster_op("owner", 2);
        let of_another = buildings_job("another", 3);
        let queue = vec![second.clone(), slope.clone(), of_another.clone()];

        let next = |queue: &Vec<QueuedJob>| -> Vec<Uuid> {
            let next = schedule.next_of_each_owner(queue.clone());
            next.iter().map(|job| job.job.id).collect()
        };
        assert_eq!(next(&queue), [of_another.job.id, slope.job.id]);
        drop(place);
        assert!(next(&queue).contains(&second.job.id));
    }

    #[test]
    fn as_few_ops_as_needed_are_stopped_and_none_when_that_is_too_little() {
        let schedule = Arc::new(JobSchedule {
            most_tiling_jobs: 8,
            ..Arc::into_inner(JobSchedule::new(200 * MEBIBYTE)).unwrap()
        });
        let _tiling = started(schedule.admit(&queued("tiler", 0), mebibytes(50)));
        let ops: Vec<JobPlace> = [("a", 40), ("b", 60), ("c", 50)]
            .map(|(owner, count)| started(schedule.admit(&raster_op(owner, 0), mebibytes(count))))
            .into();
        let stopped = || -> Vec<bool> { ops.iter().map(|op| op.stop.is_cancelled()).collect() };

        waits(&schedule, &arriving_now(queued("one", 0)), 151);
        assert_eq!(stopped(), [false, false, false]);
        waits(&schedule, &arriving_now(queued("one", 0)), 60);
        assert_eq!(stopped(), [false, true, false]);
        waits(&schedule, &arriving_now(queued("one", 0)), 60);
        assert_eq!(stopped(), [false, true, false]);
        waits(&schedule, &arriving_now(queued("one", 0)), 61);
        assert_eq!(stopped(), [false, true, true]);
    }

    #[test]
    fn no_op_is_stopped_when_one_that_is_ending_makes_the_room() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let ending = started(schedule.admit(&raster_op("a", 0), mebibytes(40)));
        waits(&schedule, &arriving_now(queued("one", 0)), 100);
        assert!(ending.stop.is_cancelled());
        let larger = started(schedule.admit(&raster_op("b", 0), mebibytes(60)));
        waits(&schedule, &arriving_now(queued("one", 0)), 40);
        assert!(!larger.stop.is_cancelled());
    }

    #[test]
    fn an_op_gives_way_when_every_job_slot_is_taken() {
        let schedule = Arc::new(JobSchedule {
            most_tiling_jobs: 2,
            ..Arc::into_inner(JobSchedule::new(100 * MEBIBYTE)).unwrap()
        });
        let first = started(schedule.admit(&raster_op("many", 0), mebibytes(1)));
        let second = started(schedule.admit(&raster_op("many", 1), mebibytes(1)));
        let slope = arriving_now(raster_op("one", 0));
        waits(&schedule, &slope, 1);
        assert_eq!(
            [&first, &second].map(|place| place.stop.is_cancelled()),
            [false, true]
        );
        drop(second);
        started(schedule.admit(&slope, mebibytes(1)));
    }

    #[test]
    fn a_fourth_op_waits_for_an_op_slot_and_an_upload_does_not() {
        let schedule = Arc::new(JobSchedule {
            most_tiling_jobs: 8,
            ..Arc::into_inner(JobSchedule::new(1000 * MEBIBYTE)).unwrap()
        });
        let mut running: Vec<JobPlace> = ["a", "b", "c"]
            .map(|owner| started(schedule.admit(&raster_op(owner, 0), mebibytes(1))))
            .into();
        let stopped = |running: &[JobPlace]| {
            let stopped = running.iter().filter(|op| op.stop.is_cancelled());
            stopped.count()
        };
        let waits_for_a_slot =
            |op: &QueuedJob| matches!(schedule.admit(op, mebibytes(1)), Admission::WaitsForOpSlot);

        assert!(matches!(
            schedule.admit(&arriving_now(raster_op("a", 0)), mebibytes(1)),
            Admission::OtherOwnersMayStart
        ));
        assert_eq!(stopped(&running), 0);
        let _upload = started(schedule.admit(&arriving_now(queued("d", 0)), mebibytes(1)));
        let fourth = arriving_now(raster_op("e", 0));
        assert!(waits_for_a_slot(&fourth));
        assert!(waits_for_a_slot(&fourth));
        assert_eq!(stopped(&running), 1);

        running.retain(|op| !op.stop.is_cancelled());
        started(schedule.admit(&fourth, mebibytes(1)));
    }

    #[test]
    fn a_slot_freed_during_a_pass_is_for_the_op_that_waited_first() {
        let schedule = Arc::new(JobSchedule {
            most_tiling_jobs: 8,
            ..Arc::into_inner(JobSchedule::new(1000 * MEBIBYTE)).unwrap()
        });
        let mut running: Vec<JobPlace> = ["a", "b", "c"]
            .map(|owner| started(schedule.admit(&raster_op(owner, 0), mebibytes(1))))
            .into();
        let first = arriving_now(raster_op("d", 0));
        let later = arriving_now(raster_op("e", 0));

        let mut queue_pass = QueuePass::new(&schedule);
        assert!(matches!(
            queue_pass.admit(&first, mebibytes(1)),
            Admission::WaitsForOpSlot
        ));
        running.retain(|op| !op.stop.is_cancelled());
        assert_eq!(running.len(), 2);
        assert!(matches!(
            queue_pass.admit(&later, mebibytes(1)),
            Admission::WaitsForOpSlot
        ));
        let _upload = started(queue_pass.admit(&queued("f", 0), mebibytes(1)));
        let _first = started(QueuePass::new(&schedule).admit(&first, mebibytes(1)));
        assert!(running.iter().all(|op| !op.stop.is_cancelled()));
    }

    #[test]
    fn an_op_that_gave_way_does_not_keep_later_ops_from_a_slot() {
        let schedule = Arc::new(JobSchedule {
            most_tiling_jobs: 8,
            ..Arc::into_inner(JobSchedule::new(1000 * MEBIBYTE)).unwrap()
        });
        let running = ["a", "b", "c"]
            .map(|owner| started(schedule.admit(&raster_op(owner, 0), mebibytes(1))));
        let mut gave_way = arriving_now(raster_op("d", 0));
        gave_way.has_given_way = true;

        let mut queue_pass = QueuePass::new(&schedule);
        assert!(matches!(
            queue_pass.admit(&gave_way, mebibytes(1)),
            Admission::WaitsForOpSlot
        ));
        assert!(running.iter().all(|op| !op.stop.is_cancelled()));
        queue_pass.admit(&arriving_now(raster_op("e", 0)), mebibytes(1));
        assert!(running.iter().any(|op| op.stop.is_cancelled()));
    }

    #[test]
    fn an_op_that_gave_way_does_not_stop_the_ops_of_others() {
        let schedule = Arc::new(JobSchedule {
            most_tiling_jobs: 8,
            ..Arc::into_inner(JobSchedule::new(1000 * MEBIBYTE)).unwrap()
        });
        let others =
            ["a", "b"].map(|owner| started(schedule.admit(&raster_op(owner, 0), mebibytes(1))));
        let mut largest = arriving_now(raster_op("c", 0));
        let place = started(schedule.admit(&largest, mebibytes(2)));
        let new = arriving_now(raster_op("d", 0));
        assert!(matches!(
            schedule.admit(&new, mebibytes(1)),
            Admission::WaitsForOpSlot
        ));
        assert!(place.stop.is_cancelled());
        drop(place);
        let _new = started(schedule.admit(&new, mebibytes(1)));

        largest.has_given_way = true;
        assert!(matches!(
            schedule.admit(&largest, mebibytes(2)),
            Admission::WaitsForOpSlot
        ));
        assert!(others.iter().all(|op| !op.stop.is_cancelled()));
    }

    #[tokio::test]
    async fn an_op_gives_way_to_a_photo_set_that_waits_for_memory() {
        for owner_of_the_op in ["many", "one"] {
            let schedule = JobSchedule::new(100 * MEBIBYTE);
            let photo_set = started(schedule.admit(&queued("one", 0), mebibytes(0)));
            let op = started(schedule.admit(&raster_op(owner_of_the_op, 0), mebibytes(100)));
            let work = schedule.take_memory(&photo_set, 100 * MEBIBYTE);
            tokio::pin!(work);
            tokio::select! {
                biased;
                () = &mut work => panic!("the photo set took the memory of a running op"),
                () = op.stop.cancelled() => {}
                () = tokio::time::sleep(std::time::Duration::from_secs(10)) => {
                    panic!("the op was not stopped")
                }
            }
            // the memory is for the photo set, whoever comes next
            waits(&schedule, &arriving_now(raster_op("third", 0)), 1);
            drop(op);
            work.await;
            waits(&schedule, &arriving_now(raster_op("third", 0)), 1);
        }
    }

    #[test]
    fn owners_with_many_ops_take_turns_and_each_op_is_stopped_once_at_most() {
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let owners = ["a", "b", "c"];
        let mut waiting: Vec<QueuedJob> = Vec::new();
        let mut running: Vec<(QueuedJob, JobPlace)> = Vec::new();
        let mut finished: Vec<String> = Vec::new();
        let mut starts = 0;
        for step in 0.. {
            // the next owner's ops come while an op of the one before is running
            if let Some(owner) = owners.get(step) {
                waiting.extend((0..3).map(|_| arriving_now(raster_op(owner, 0))));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            for job in schedule.next_of_each_owner(waiting.clone()) {
                match schedule.admit(&job, mebibytes(100)) {
                    Admission::Started { place, .. } => {
                        starts += 1;
                        waiting.retain(|other| other.job.id != job.job.id);
                        running.push((job, place));
                    }
                    Admission::OtherOwnersMayStart | Admission::WaitsForOpSlot => continue,
                    Admission::WaitsForMemory => break,
                }
            }
            let Some((mut job, place)) = running.pop() else {
                break;
            };
            if place.stop.is_cancelled() {
                assert!(!job.has_given_way);
                job.has_given_way = true;
                waiting.insert(0, job);
            } else if step >= owners.len() {
                finished.extend(job.owner_id);
            } else {
                running.push((job, place));
            }
        }
        assert_eq!(finished.len(), 9);
        for round in finished.chunks(3) {
            let mut round = round.to_vec();
            round.sort();
            assert_eq!(round, owners);
        }
        assert!(starts <= 2 * finished.len());
    }
}
