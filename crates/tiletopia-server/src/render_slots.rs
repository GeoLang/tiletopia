use std::time::Duration;

use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::timeout;

// map libraries do not ask again for a tile that was answered with 503
const LONGEST_WAIT: Duration = Duration::from_secs(2);

pub struct RenderSlots {
    slots: Semaphore,
    longest_wait: Duration,
}

impl Default for RenderSlots {
    fn default() -> Self {
        // a cold tile takes one core for a few hundred milliseconds
        let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
        RenderSlots::new(cores, LONGEST_WAIT)
    }
}

impl RenderSlots {
    pub fn new(slots: usize, longest_wait: Duration) -> Self {
        RenderSlots {
            slots: Semaphore::new(slots),
            longest_wait,
        }
    }

    pub(crate) async fn take(&self) -> Option<SemaphorePermit<'_>> {
        timeout(self.longest_wait, self.slots.acquire())
            .await
            .ok()?
            .ok()
    }
}
