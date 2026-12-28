use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

use crate::raster_ops::Refusal;

const LONGEST_TURN: Duration = Duration::from_millis(50);
// nginx gives an answer 60 seconds
pub(super) const LONGEST_REQUEST: Duration = Duration::from_secs(50);

// a tokio semaphore serves the longest waiting first, so the requests take turns
static TABLE_PLACES: LazyLock<Semaphore> = LazyLock::new(a_quarter_of_the_processors);
static CLICK_PLACES: LazyLock<Semaphore> = LazyLock::new(a_quarter_of_the_processors);

fn a_quarter_of_the_processors() -> Semaphore {
    let processors = std::thread::available_parallelism().map_or(1, |count| count.get());
    Semaphore::new((processors / 4).max(1))
}

#[derive(Clone, Copy)]
pub(super) enum Work {
    Click,
    Table,
}

impl Work {
    async fn place(self) -> SemaphorePermit<'static> {
        let places = match self {
            Work::Click => &CLICK_PLACES,
            Work::Table => &TABLE_PLACES,
        };
        places
            .acquire()
            .await
            .expect("the semaphore is never closed")
    }
}

pub(super) struct Turns {
    work: Work,
    place: Option<SemaphorePermit<'static>>,
    turn_started: Instant,
    request_started: Instant,
    client_left: CancellationToken,
}

pub(super) fn out_of_time() -> Refusal {
    Refusal::new(
        StatusCode::SERVICE_UNAVAILABLE,
        format!(
            "the values were not ready after {} seconds, send fewer places at once or try again later",
            LONGEST_REQUEST.as_secs()
        ),
    )
}

impl Turns {
    pub(super) async fn begin(
        work: Work,
        client_left: CancellationToken,
        request_started: Instant,
    ) -> Turns {
        Turns {
            work,
            place: Some(work.place().await),
            turn_started: Instant::now(),
            request_started,
            client_left,
        }
    }

    pub(super) async fn give_way(&mut self) -> Result<(), Refusal> {
        if self.client_left.is_cancelled() {
            return Err(Refusal::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "the client has left",
            ));
        }
        if self.request_started.elapsed() > LONGEST_REQUEST {
            return Err(out_of_time());
        }
        if self.turn_started.elapsed() > LONGEST_TURN {
            self.place = None;
            self.place = Some(self.work.place().await);
            self.turn_started = Instant::now();
        }
        Ok(())
    }
}
