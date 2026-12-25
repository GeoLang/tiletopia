use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db::QueuedJob;
use crate::elevation::{
    BUILD_BUDGET_BYTES, CONCURRENT_BUILDS, JOB_BUDGET_BYTES, TASK_MEMORY_BYTES,
};

pub const MEMORY_LIMIT_VAR: &str = "TILETOPIA_MEMORY_LIMIT_MIB";
const BYTES_PER_MEBIBYTE: u64 = 1024 * 1024;

pub fn tiling_memory_from_env() -> Result<u64, String> {
    tiling_memory(crate::tile_cache::setting_text(MEMORY_LIMIT_VAR).as_deref())
}

fn tiling_memory(raw: Option<&str>) -> Result<u64, String> {
    let least_mebibytes = TASK_MEMORY_BYTES / BYTES_PER_MEBIBYTE;
    let mebibytes = match raw {
        None => least_mebibytes,
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|mebibytes| (least_mebibytes..=u64::MAX / BYTES_PER_MEBIBYTE).contains(mebibytes))
            .ok_or_else(|| {
                format!(
                    "{MEMORY_LIMIT_VAR} is {raw:?}, expected a whole number of mebibytes of at least {least_mebibytes}"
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
    cancellation: CancellationToken,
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

    fn tiling_jobs_of(&self, owner: &Owner) -> usize {
        self.running
            .values()
            .filter(|job| job.memory_bytes > 0 && job.owner == *owner)
            .count()
    }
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
    // the other owners' jobs are still worth a look
    KeepsMemoryForOtherOwners,
    WaitsForMemory,
}

pub(crate) struct JobPlace {
    schedule: Arc<JobSchedule>,
    job_id: Uuid,
    pub(crate) cancellation: CancellationToken,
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

    pub(crate) fn tiling_memory_bytes(&self) -> u64 {
        self.tiling_memory_bytes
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
            if !asset_is_busy && !has_an_older_job {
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
        let free = self.tiling_memory_bytes - state.memory_in_use();
        let left_for_others = JOB_BUDGET_BYTES.min(self.tiling_memory_bytes / 2);
        if memory.least_bytes > 0 {
            let has_no_room = memory.least_bytes > free
                || state.tiling_jobs() >= self.most_tiling_jobs
                || state.jobs_waiting_for_memory > 0;
            let owner_is_tiling = state.tiling_jobs_of(&queued.owner_id) > 0;
            if owner_is_tiling && (has_no_room || free - memory.least_bytes < left_for_others) {
                return Admission::KeepsMemoryForOtherOwners;
            }
            if has_no_room {
                return Admission::WaitsForMemory;
            }
        }
        let memory_bytes = free
            .saturating_sub(left_for_others)
            .clamp(memory.least_bytes, memory.most_bytes);
        state.turns += 1;
        let turn = state.turns;
        state
            .last_turn_of_owner
            .insert(queued.owner_id.clone(), turn);
        let cancellation = CancellationToken::new();
        state.running.insert(
            queued.job.id,
            RunningJob {
                asset_id: queued.job.asset_id,
                owner: queued.owner_id.clone(),
                memory_bytes,
                cancellation: cancellation.clone(),
            },
        );
        Admission::Started {
            place: JobPlace {
                schedule: Arc::clone(self),
                job_id: queued.job.id,
                cancellation,
            },
            memory_bytes,
        }
    }

    // photo sets hold no memory while NodeODM works, so they ask for it once they have something to tile
    pub(crate) async fn take_memory(&self, place: &JobPlace, memory_bytes: u64) {
        self.lock().jobs_waiting_for_memory += 1;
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
        }
    }

    fn started(admission: Admission) -> JobPlace {
        match admission {
            Admission::Started { place, .. } => place,
            Admission::KeepsMemoryForOtherOwners | Admission::WaitsForMemory => {
                panic!("the job did not start")
            }
        }
    }

    #[test]
    fn the_memory_limit_leaves_out_the_two_build_slots() {
        assert_eq!(tiling_memory(None).unwrap() / MEBIBYTE, 341);
        assert_eq!(
            tiling_memory(Some("4096")).unwrap() - tiling_memory(None).unwrap(),
            3072 * MEBIBYTE
        );
        for raw in ["1023", "lots", "-1", "99999999999999999999"] {
            let error = tiling_memory(Some(raw)).unwrap_err();
            assert!(error.contains(MEMORY_LIMIT_VAR), "{error}");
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
        let schedule = JobSchedule::new(100 * MEBIBYTE);
        let _first = started(schedule.admit(&queued("many", 0), JobMemory::fixed(30 * MEBIBYTE)));
        let _second = started(schedule.admit(&queued("many", 1), JobMemory::fixed(20 * MEBIBYTE)));
        assert!(matches!(
            schedule.admit(&queued("many", 2), JobMemory::fixed(10 * MEBIBYTE)),
            Admission::KeepsMemoryForOtherOwners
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
}
