//! The incremental embedding budget (D2.5): a machine-local CPU budget
//! and idle-first scheduler for background embedding work.
//!
//! Background indexing must never degrade foreground use. Two mechanisms:
//!
//! 1. **Idle-first scheduling** — while any part of the shell holds a
//!    [`ForegroundGuard`], background embedding calls defer (typed
//!    [`AiError::EmbeddingDeferred`]) without touching the model, and
//!    resume automatically once the last guard drops.
//! 2. **Rolling-hour CPU budget** — every embedding call is charged its
//!    duration against a sliding window (one hour by default); once the
//!    window's spend reaches the ceiling, further calls defer until the
//!    window slides far enough to admit them again.
//!
//! A deferral is a pause, not a failure: the caller (the indexing loop,
//! the `embed.text` capability) sees the typed error, retries later, and
//! loses nothing. Deferred calls never reach the inner backend.
//!
//! CPU-time accounting: embedding runs single-threaded at full tilt, so
//! the wall-clock duration of an `embed` call is a faithful proxy for
//! the CPU time it consumed. If a backend ever fans out across threads,
//! swap the measurement for per-thread process-time accounting — the
//! budget's contract stays the same.
//!
//! The budget is fully local: it reads no files, opens no sockets, and
//! its state lives only inside the process.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::backend::{BackendInfo, BackendStatus, EmbeddingBackend};
use crate::error::{AiError, AiResult};

/// Default ceiling: 30 CPU-minutes per rolling hour. Half the machine at
/// most, and only when the shell is otherwise idle — enough to index a
/// large corpus in the background without ever monopolizing the CPU.
pub const DEFAULT_MAX_CPU_MINUTES_PER_HOUR: f64 = 30.0;

/// Sliding window the budget is spent against. One hour is the product
/// promise ("max CPU minutes/hour"); narrower windows exist for tests.
const DEFAULT_WINDOW: Duration = Duration::from_secs(3600);

/// Tunables for [`EmbeddingBudget`]. `max_cpu_minutes_per_hour` is the
/// product-facing knob; `window` exists so tests can exercise the slide
/// without sleeping an hour.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingBudgetConfig {
    /// Maximum embedding CPU time per rolling [`Self::window`], in
    /// minutes. `0.0` defers everything; the default is
    /// [`DEFAULT_MAX_CPU_MINUTES_PER_HOUR`].
    pub max_cpu_minutes_per_hour: f64,
    /// Sliding window the spend is measured against.
    pub window: Duration,
}

impl Default for EmbeddingBudgetConfig {
    fn default() -> Self {
        Self {
            max_cpu_minutes_per_hour: DEFAULT_MAX_CPU_MINUTES_PER_HOUR,
            window: DEFAULT_WINDOW,
        }
    }
}

/// Why a background embedding call was paused. Displayed in the typed
/// [`AiError::EmbeddingDeferred`] the caller sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferReason {
    /// The shell is doing foreground work — idle-first scheduling says
    /// background embedding waits until the guard drops.
    ForegroundActive,
    /// The rolling window's CPU spend reached the ceiling; retry when
    /// the window has slid this far.
    BudgetExhausted { retry_in: Duration },
}

impl fmt::Display for DeferReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForegroundActive => {
                write!(f, "foreground load active — resuming when idle")
            }
            Self::BudgetExhausted { retry_in } => write!(
                f,
                "hourly embedding budget spent — retry in {:.1}s",
                retry_in.as_secs_f32()
            ),
        }
    }
}

/// One completed embedding call: when it finished and how much CPU it
/// consumed. Old events leave the window as it slides.
#[derive(Debug)]
struct WorkEvent {
    at: Instant,
    cpu: Duration,
}

#[derive(Debug)]
struct Shared {
    config: EmbeddingBudgetConfig,
    events: Mutex<VecDeque<WorkEvent>>,
    foreground: AtomicUsize,
}

/// A shared handle to the machine-local embedding budget. Clone it to
/// hand the same budget to every wrapper and to the shell surface that
/// reports remaining budget.
#[derive(Debug, Clone)]
pub struct EmbeddingBudget {
    shared: Arc<Shared>,
}

impl EmbeddingBudget {
    pub fn new(config: EmbeddingBudgetConfig) -> Self {
        Self {
            shared: Arc::new(Shared {
                config,
                events: Mutex::new(VecDeque::new()),
                foreground: AtomicUsize::new(0),
            }),
        }
    }

    pub fn config(&self) -> &EmbeddingBudgetConfig {
        &self.shared.config
    }

    /// Raise the foreground-load level for the guard's lifetime: while
    /// any guard is alive, background embedding defers. Nesting guards
    /// is fine — the level drops when the last one drops.
    pub fn foreground_guard(&self) -> ForegroundGuard {
        self.shared.foreground.fetch_add(1, Ordering::SeqCst);
        ForegroundGuard {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn foreground_active(&self) -> bool {
        self.shared.foreground.load(Ordering::SeqCst) > 0
    }

    /// CPU time charged against the current window.
    pub fn consumed_cpu_in_window(&self) -> Duration {
        self.window_state(|events, cutoff| {
            events
                .iter()
                .filter(|event| match cutoff {
                    Some(cutoff) => event.at >= cutoff,
                    None => true,
                })
                .map(|event| event.cpu)
                .sum()
        })
    }

    /// Budget left in the current window (zero once spent).
    pub fn remaining(&self) -> Duration {
        self.cpu_budget()
            .saturating_sub(self.consumed_cpu_in_window())
    }

    /// Decide whether a background embedding call may run now: defer
    /// under foreground load (idle-first), defer when the budget is
    /// spent, otherwise admit the call.
    pub fn try_acquire(&self) -> Result<(), DeferReason> {
        if self.foreground_active() {
            return Err(DeferReason::ForegroundActive);
        }
        let budget = self.cpu_budget();
        let consumed = self.consumed_cpu_in_window();
        if consumed >= budget {
            // The window frees up when its oldest surviving event
            // (if any) slides past the edge.
            let retry_in = self.window_state(|events, cutoff| {
                let aged_out = |at: std::time::Instant| match cutoff {
                    Some(cutoff) => at < cutoff,
                    // Window longer than the clock has run: nothing
                    // has aged out yet.
                    None => false,
                };
                events.front().filter(|event| aged_out(event.at)).map_or(
                    self.shared.config.window,
                    |oldest| match cutoff {
                        Some(cutoff) => oldest
                            .at
                            .checked_duration_since(cutoff)
                            .unwrap_or(Duration::ZERO),
                        None => self.shared.config.window,
                    },
                )
            });
            return Err(DeferReason::BudgetExhausted { retry_in });
        }
        Ok(())
    }

    /// Run one embedding work item under the budget: acquire, time the
    /// call (wall clock ≈ CPU time for single-threaded embedding), and
    /// charge it even when the work fails — a failed call still burned
    /// the CPU. A deferral becomes [`AiError::EmbeddingDeferred`] and
    /// never invokes `work`.
    pub fn run<T>(&self, work: impl FnOnce() -> AiResult<T>) -> AiResult<T> {
        self.try_acquire()
            .map_err(|reason| AiError::EmbeddingDeferred(reason.to_string()))?;
        let start = Instant::now();
        let result = work();
        self.record(start.elapsed());
        result
    }

    fn record(&self, cpu: Duration) {
        let mut events = self.lock_events();
        events.push_back(WorkEvent {
            at: Instant::now(),
            cpu,
        });
        if let Some(cutoff) = self.cutoff() {
            while events.front().is_some_and(|event| event.at < cutoff) {
                events.pop_front();
            }
        }
    }

    fn cpu_budget(&self) -> Duration {
        let minutes = self.shared.config.max_cpu_minutes_per_hour.max(0.0);
        Duration::from_secs_f64(minutes * 60.0)
    }

    /// The instant events older than the window stop counting — `None`
    /// when the window is longer than the clock has run (everything
    /// recorded so far still counts).
    fn cutoff(&self) -> Option<Instant> {
        Instant::now().checked_sub(self.shared.config.window)
    }

    fn window_state<T>(&self, read: impl FnOnce(&VecDeque<WorkEvent>, Option<Instant>) -> T) -> T {
        let events = self.lock_events();
        read(&events, self.cutoff())
    }

    fn lock_events(&self) -> std::sync::MutexGuard<'_, VecDeque<WorkEvent>> {
        self.shared
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        // A guard released more times than taken would be a logic bug;
        // saturate at zero rather than let the level wrap negative.
        let previous = self.shared.foreground.fetch_sub(1, Ordering::SeqCst);
        if previous == 0 {
            self.shared.foreground.store(0, Ordering::SeqCst);
        }
    }
}

impl fmt::Debug for ForegroundGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForegroundGuard").finish()
    }
}

/// RAII marker of foreground load. Hold one for the duration of the
/// foreground work that background indexing must yield to.
pub struct ForegroundGuard {
    shared: Arc<Shared>,
}

/// An `EmbeddingBackend` wrapped in the D2.5 budget: every `embed`
/// call goes through [`EmbeddingBudget::run`], so whichever concrete
/// backend sits underneath — the ONNX encoder or the stub fallback —
/// yields under foreground load and respects the hourly CPU ceiling.
pub struct BudgetedEmbeddingBackend<B> {
    inner: B,
    budget: EmbeddingBudget,
}

impl<B> BudgetedEmbeddingBackend<B> {
    pub fn new(inner: B, budget: EmbeddingBudget) -> Self {
        Self { inner, budget }
    }

    /// The budget this wrapper charges, for status surfaces and for
    /// taking foreground guards at the call site.
    pub fn budget(&self) -> &EmbeddingBudget {
        &self.budget
    }

    pub fn inner(&self) -> &B {
        &self.inner
    }
}

impl<B: EmbeddingBackend> EmbeddingBackend for BudgetedEmbeddingBackend<B> {
    // Identity passes through: the budget changes when work runs, not
    // which model serves it (BackendInfo.name is a `&'static str`, so
    // the wrapper cannot and should not rewrite it).
    fn info(&self) -> BackendInfo {
        self.inner.info()
    }

    fn status(&self) -> BackendStatus {
        self.inner.status()
    }

    fn dimensions(&self) -> AiResult<usize> {
        self.inner.dimensions()
    }

    fn embed(&self, text: &str) -> AiResult<Vec<f32>> {
        self.budget.run(|| self.inner.embed(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A controllable stand-in backend: sleeps a fixed cost per embed
    /// (so the budget has something to charge) and counts calls so the
    /// tests can prove a deferred call never reached it.
    struct FakeBackend {
        cost: Duration,
        calls: Arc<AtomicUsize>,
    }

    impl FakeBackend {
        fn new(cost: Duration) -> (Self, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    cost,
                    calls: Arc::clone(&calls),
                },
                calls,
            )
        }
    }

    impl EmbeddingBackend for FakeBackend {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "fake",
                runtime: "test",
                model: String::new(),
            }
        }

        fn status(&self) -> BackendStatus {
            BackendStatus::Ready
        }

        fn dimensions(&self) -> AiResult<usize> {
            Ok(4)
        }

        fn embed(&self, _text: &str) -> AiResult<Vec<f32>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.cost);
            Ok(vec![0.0; 4])
        }
    }

    #[test]
    fn foreground_load_defers_and_idle_resumes() {
        let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
        let (fake, calls) = FakeBackend::new(Duration::ZERO);
        let backend = BudgetedEmbeddingBackend::new(fake, budget.clone());

        let guard = budget.foreground_guard();
        let err = backend.embed("hello").expect_err("defer while foreground");
        assert!(
            matches!(err, AiError::EmbeddingDeferred(ref msg) if msg.contains("foreground")),
            "typed foreground deferral, got {err:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "deferred call never ran");
        assert!(budget.foreground_active());

        drop(guard);
        assert!(!budget.foreground_active());
        backend.embed("hello").expect("resumes when idle");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn nested_foreground_guards_defer_until_the_last_drops() {
        let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
        let guard1 = budget.foreground_guard();
        let guard2 = budget.foreground_guard();
        drop(guard1);
        assert!(budget.foreground_active(), "one guard still held");
        drop(guard2);
        assert!(!budget.foreground_active());
        assert!(budget.try_acquire().is_ok());
    }

    #[test]
    fn hourly_budget_defers_then_refills_as_the_window_slides() {
        // A rolling window admits at most `window` worth of work at
        // once, so the budget must be smaller than the window for
        // exhaustion to be reachable at all: 30 ms a call against a
        // 120 ms budget in a 500 ms window fits ~4 calls.
        let budget = EmbeddingBudget::new(EmbeddingBudgetConfig {
            max_cpu_minutes_per_hour: 0.002, // 120 ms of CPU
            window: Duration::from_millis(500),
        });
        let (fake, calls) = FakeBackend::new(Duration::from_millis(30));
        let backend = BudgetedEmbeddingBackend::new(fake, budget.clone());

        // Run until the budget is spent: 30 ms a call against 600 ms
        // means ~20 calls fit — the guard exists only so a broken
        // accounting (budget never enforced) fails fast instead of
        // looping forever.
        let mut admitted = 0;
        let spent = loop {
            match backend.embed("hello") {
                Ok(_) => admitted += 1,
                Err(err) => break err,
            }
            assert!(admitted < 30, "budget never enforced");
        };
        assert!(
            matches!(spent, AiError::EmbeddingDeferred(ref msg) if msg.contains("budget")),
            "typed budget deferral, got {spent:?}"
        );
        assert!(admitted >= 2, "a 120 ms budget admits several 30 ms calls");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            admitted,
            "deferred call never reached the backend"
        );
        assert!(budget.remaining().is_zero());

        // The deferral names when the window will admit work again…
        let DeferReason::BudgetExhausted { retry_in } = budget.try_acquire().unwrap_err() else {
            panic!("still spent");
        };
        assert!(retry_in <= budget.config().window);

        // …and once it slides, embedding resumes on its own.
        std::thread::sleep(retry_in + Duration::from_millis(30));
        backend.embed("hello").expect("budget refilled");
        assert_eq!(calls.load(Ordering::SeqCst), admitted + 1);
    }

    #[test]
    fn foreground_load_wins_over_the_budget() {
        // A spent budget must not change the reported reason: while the
        // shell is busy, the caller is told it is foreground load.
        let budget = EmbeddingBudget::new(EmbeddingBudgetConfig {
            max_cpu_minutes_per_hour: 0.0,
            window: Duration::from_secs(3600),
        });
        let guard = budget.foreground_guard();
        assert_eq!(budget.try_acquire(), Err(DeferReason::ForegroundActive));
        drop(guard);
        assert!(matches!(
            budget.try_acquire(),
            Err(DeferReason::BudgetExhausted { .. })
        ));
    }

    #[test]
    fn failed_work_is_still_charged() {
        struct FailingBackend;
        impl EmbeddingBackend for FailingBackend {
            fn info(&self) -> BackendInfo {
                BackendInfo {
                    name: "failing",
                    runtime: "test",
                    model: String::new(),
                }
            }
            fn status(&self) -> BackendStatus {
                BackendStatus::Ready
            }
            fn dimensions(&self) -> AiResult<usize> {
                Ok(4)
            }
            fn embed(&self, _text: &str) -> AiResult<Vec<f32>> {
                // Burn real time before failing so the charged duration
                // is far above the clock's tick resolution.
                std::thread::sleep(Duration::from_millis(5));
                Err(AiError::BackendUnavailable("broken model".into()))
            }
        }

        let cost = Duration::from_millis(5);
        let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
        let backend = BudgetedEmbeddingBackend::new(FailingBackend, budget.clone());
        assert!(backend.embed("x").is_err());
        let consumed = budget.consumed_cpu_in_window();
        assert!(
            consumed >= cost,
            "a failed call still burns CPU — it is charged, got {consumed:?}"
        );
    }

    #[test]
    fn accounting_matches_completed_work() {
        let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
        let cost = Duration::from_millis(10);
        let (fake, _calls) = FakeBackend::new(cost);
        let backend = BudgetedEmbeddingBackend::new(fake, budget.clone());

        let consumed_before = budget.consumed_cpu_in_window();
        backend.embed("hello").expect("runs within budget");
        let consumed = budget
            .consumed_cpu_in_window()
            .checked_sub(consumed_before)
            .expect("window accounting only grows");
        assert!(
            consumed >= cost,
            "the call is charged at least its model time, got {consumed:?}"
        );
        assert!(
            consumed < cost + Duration::from_millis(100),
            "no runaway accounting, got {consumed:?}"
        );
    }
}
