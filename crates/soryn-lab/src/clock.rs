//! Sleep abstraction behind which all host waiting runs (spec D1: restart
//! backoff behind an injectable fake clock). Real hosts use
//! [`TokioSleeper`]; tests use [`FakeSleeper`], which records the requested
//! delays instead of elapsing them so restart schedules are asserted
//! deterministically, not timed.
//!
//! Budget *deadlines* (init budget, drain budget) stay on the real clock —
//! the fake clock's job is the deterministic backoff sequence, not pacing.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

/// A boxed sleep future. Boxed rather than `impl Future` so the trait stays
/// usable across the `tokio::spawn` boundary in the supervisor task without
/// lifetime-variance surprises (the RPITIT "Send is not general enough"
/// trap) — one small allocation per sleep is irrelevant at poll/backoff
/// intervals.
pub type SleepFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

pub trait Sleeper: Send + Sync + 'static {
    fn sleep(&self, delay: Duration) -> SleepFuture<'_>;
}

/// Real host sleeper: tokio's timer.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, delay: Duration) -> SleepFuture<'_> {
        Box::pin(tokio::time::sleep(delay))
    }
}

/// Test sleeper: records every requested delay and returns immediately.
///
/// Because the fake never elapses time, hosts must not rely on it for
/// pacing — tests pair it with short budgets. Each `sleep` still awaits
/// (ready future), so callers that add a `yield_now` stay fair. Clones
/// share the record, so a test can keep a handle while the host owns a
/// boxed clone behind `Box<dyn Sleeper>`.
#[derive(Debug, Clone, Default)]
pub struct FakeSleeper {
    delays: Arc<Mutex<Vec<Duration>>>,
}

impl FakeSleeper {
    pub fn new() -> Self {
        Self::default()
    }

    /// The backoff delays requested so far, in order — the deterministic
    /// assertion surface for restart schedules.
    pub fn delays(&self) -> Vec<Duration> {
        // Poisoned mutex: the record is diagnostics; a dropped record is a
        // silent failure (house convention, automation runtime.rs).
        self.delays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Sleeper for FakeSleeper {
    fn sleep(&self, delay: Duration) -> SleepFuture<'_> {
        self.delays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(delay);
        Box::pin(std::future::ready(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fake_sleeper_records_without_elapsing() {
        let sleeper = FakeSleeper::new();
        sleeper.sleep(Duration::from_millis(40)).await;
        sleeper.sleep(Duration::from_millis(80)).await;
        assert_eq!(
            sleeper.delays(),
            vec![Duration::from_millis(40), Duration::from_millis(80)]
        );
    }
}
