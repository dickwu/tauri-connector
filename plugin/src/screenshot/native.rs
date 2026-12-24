//! Calls into the operating system that answer through a callback: maybe long
//! after the capture gave up, maybe never.

use super::{CaptureError, RawFrame};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit, oneshot};
use tokio::time::{Instant, timeout_at};

/// Where a native call leaves its result, once.
pub(super) struct CallbackSlot<T: 'static = RawFrame> {
    sender: Option<oneshot::Sender<Result<T, String>>>,
    /// Kept until the call completes: the system is still busy with it after
    /// the capture gave up.
    permit: Option<SemaphorePermit<'static>>,
}
pub(super) type Callback<T = RawFrame> = Arc<Mutex<CallbackSlot<T>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T> CallbackSlot<T> {
    fn wanted(&self) -> bool {
        self.sender.as_ref().is_some_and(|to| !to.is_closed())
    }
}

/// Whether somebody still waits for the result.
pub(super) fn callback_pending<T>(callback: &Callback<T>) -> bool {
    lock(callback).wanted()
}

pub(super) fn finish_callback<T>(callback: &Callback<T>, result: Result<T, String>) {
    let mut slot = lock(callback);
    slot.permit.take();
    if let Some(sender) = slot.sender.take() {
        // After a timeout nobody listens, and this only drops the pixels.
        let _ = sender.send(result);
    }
}

/// A call under way, and since when.
type Held<T> = (Instant, Weak<Mutex<CallbackSlot<T>>>);

/// How many calls of one kind may be under way.
pub(super) struct Slots<T: 'static> {
    free: Semaphore,
    held: Mutex<Vec<Held<T>>>,
    /// A call that takes longer than this is not going to complete.
    stuck: Duration,
}

impl<T> Slots<T> {
    pub(super) const fn new(count: usize, stuck: Duration) -> Self {
        Self {
            free: Semaphore::const_new(count),
            held: Mutex::new(Vec::new()),
            stuck,
        }
    }

    /// Makes one call through `start`. The wait for a free slot is part of the
    /// limit, so that a hung call never costs a later capture more than that.
    pub(super) async fn call(
        &'static self,
        what: &str,
        limit: Duration,
        start: impl FnOnce(Callback<T>) -> Result<(), String>,
    ) -> Result<T, CaptureError> {
        let until = Instant::now() + limit;
        let late = |happened: &str| {
            let message = format!("{what} {happened} within {} ms", limit.as_millis());
            CaptureError::new("capture_timeout", message)
        };
        let permit = self
            .slot(what, until)
            .await
            .ok_or_else(|| late("got no turn, because earlier ones did not complete,"))?;
        let (sender, receiver) = oneshot::channel();
        let callback = Arc::new(Mutex::new(CallbackSlot {
            sender: Some(sender),
            permit: Some(permit),
        }));
        lock(&self.held).push((Instant::now(), Arc::downgrade(&callback)));
        start(callback)?;
        match timeout_at(until, receiver).await {
            Ok(Ok(result)) => result.map_err(CaptureError::from),
            Ok(Err(_)) => Err(CaptureError::new(
                "capture_failed",
                format!("the system dropped {what}"),
            )),
            Err(_) => Err(late("did not complete")),
        }
    }

    async fn slot(&'static self, what: &str, until: Instant) -> Option<SemaphorePermit<'static>> {
        loop {
            self.take_back(what);
            let look_again = until.min(Instant::now() + Duration::from_secs(1));
            if let Ok(Ok(permit)) = timeout_at(look_again, self.free.acquire()).await {
                return Some(permit);
            }
            if Instant::now() >= until {
                return None;
            }
        }
    }

    /// Frees the slots of calls that nobody waits for and that are stuck.
    fn take_back(&self, what: &str) {
        lock(&self.held).retain(|(since, callback)| {
            let Some(callback) = callback.upgrade() else {
                return false;
            };
            let mut slot = lock(&callback);
            if slot.permit.is_some() && !slot.wanted() && since.elapsed() >= self.stuck {
                slot.permit.take();
                eprintln!(
                    "[connector][screenshot] {what} has not completed for {} s; no longer counting it",
                    since.elapsed().as_secs()
                );
            }
            slot.permit.is_some()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(count: usize, stuck_ms: u64) -> &'static Slots<u8> {
        Box::leak(Box::new(Slots::new(count, Duration::from_millis(stuck_ms))))
    }
    const SHORT: Duration = Duration::from_millis(60);

    #[tokio::test]
    async fn a_callback_counts_once_and_a_late_one_is_dropped() {
        let slots = slots(1, 60_000);
        let mut kept = None;
        let answer = slots
            .call("a test", SHORT, |callback| {
                assert!(callback_pending(&callback));
                finish_callback(&callback, Ok(1));
                assert!(!callback_pending(&callback));
                finish_callback(&callback, Ok(2));
                Ok(())
            })
            .await;
        assert_eq!(answer, Ok(1));

        let late = slots
            .call("a test", SHORT, |callback| {
                kept = Some(callback);
                Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(late.code, "capture_timeout");
        let callback = kept.unwrap();
        assert!(!callback_pending(&callback));
        finish_callback(&callback, Ok(3));
    }

    #[tokio::test]
    async fn waiting_for_a_slot_counts_against_the_limit() {
        let slots = slots(1, 60_000);
        let mut hung = None;
        let hang = |callback| {
            hung = Some(callback);
            Ok(())
        };
        assert!(slots.call("a hung call", SHORT, hang).await.is_err());

        let started = Instant::now();
        let error = slots
            .call("the next call", SHORT, |_| panic!("no slot is free"))
            .await
            .unwrap_err();
        assert_eq!(error.code, "capture_timeout");
        assert!(started.elapsed() < Duration::from_millis(900), "{error}");

        // The system completes the call after all.
        finish_callback(hung.as_ref().unwrap(), Ok(9));
        let answer = slots
            .call("the next call", SHORT, |callback| {
                finish_callback(&callback, Ok(1));
                Ok(())
            })
            .await;
        assert_eq!(answer, Ok(1));
    }

    #[tokio::test]
    async fn the_slot_of_a_call_that_never_completes_is_used_again() {
        let slots = slots(1, 80);
        let mut hung = None;
        let hang = |callback| {
            hung = Some(callback);
            Ok(())
        };
        assert!(slots.call("a hung call", SHORT, hang).await.is_err());
        tokio::time::sleep(SHORT).await;
        let answer = slots
            .call("the next call", SHORT, |callback| {
                finish_callback(&callback, Ok(1));
                Ok(())
            })
            .await;
        assert_eq!(answer, Ok(1), "the first call is stuck, not running");
        // Its late completion must not free a slot a second time.
        finish_callback(hung.as_ref().unwrap(), Ok(9));
        assert_eq!(slots.free.available_permits(), 1);
    }

    #[tokio::test]
    async fn a_long_call_somebody_waits_for_keeps_its_slot() {
        let slots = slots(1, 0);
        let (first, second) = tokio::join!(
            slots.call("a slow call", Duration::from_millis(300), |callback| {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    finish_callback(&callback, Ok(1));
                });
                Ok(())
            }),
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                slots
                    .call("a second call", SHORT, |_| panic!("no slot is free"))
                    .await
            }
        );
        assert_eq!(first, Ok(1));
        assert_eq!(second.unwrap_err().code, "capture_timeout");
    }
}
