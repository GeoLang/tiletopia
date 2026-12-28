use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use tiletopia_ingest::IngestError;
use tokio::sync::{OwnedMutexGuard, Semaphore, SemaphorePermit};

const TIME_LIMIT: Duration = Duration::from_secs(600);

// a cut takes one of the two build slots, and downloaded terrain needs the other
static PLACE: Semaphore = Semaphore::const_new(1);

type OwnersTurn = tokio::sync::Mutex<()>;
static TURNS: LazyLock<Mutex<HashMap<String, Weak<OwnersTurn>>>> = LazyLock::new(Mutex::default);

pub(crate) struct CutPlace {
    _place: SemaphorePermit<'static>,
    _turn: OwnedMutexGuard<()>,
}

impl CutPlace {
    pub(crate) async fn of_owner(owner_id: &str) -> Self {
        let turn = {
            let mut turns = TURNS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            turns.retain(|_, turn| turn.strong_count() > 0);
            let known = turns.get(owner_id).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let turn = Arc::new(OwnersTurn::default());
                turns.insert(owner_id.to_string(), Arc::downgrade(&turn));
                turn
            })
        };
        // the place is given in the order it is asked for, so each owner asks for one at a time
        let turn = turn.lock_owned().await;
        let place = PLACE.acquire().await;
        CutPlace {
            _place: place.expect("the semaphore is never closed"),
            _turn: turn,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Deadline(Instant);

impl Deadline {
    pub(crate) fn from_now() -> Self {
        Deadline(Instant::now() + TIME_LIMIT)
    }

    pub(crate) fn check(&self) -> Result<(), IngestError> {
        if Instant::now() < self.0 {
            return Ok(());
        }
        Err(IngestError::TooLarge(format!(
            "stopped after {} minutes: use a smaller model, or an area with fewer corners",
            TIME_LIMIT.as_secs() / 60
        )))
    }

    #[cfg(test)]
    pub(crate) fn passed() -> Self {
        Deadline(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_second_cut_of_one_owner_waits_behind_another_owners_first() {
        let running = CutPlace::of_owner("ada").await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut waiting = Vec::new();
        for (owner, name) in [("ada", "ada 2"), ("ada", "ada 3"), ("bo", "bo 1")] {
            let order = Arc::clone(&order);
            waiting.push(tokio::spawn(async move {
                let place = CutPlace::of_owner(owner).await;
                order.lock().unwrap().push(name);
                drop(place);
            }));
            tokio::task::yield_now().await;
        }
        drop(running);
        for cut in waiting {
            cut.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["bo 1", "ada 2", "ada 3"]);
    }

    #[test]
    fn a_passed_deadline_says_what_to_change() {
        assert!(Deadline::from_now().check().is_ok());
        let refusal = Deadline::passed().check().unwrap_err().to_string();
        assert!(refusal.contains("fewer corners"), "{refusal}");
    }
}
