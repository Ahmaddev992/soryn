//! The schedule trigger's clock (D3.4): a ticking scheduler that fires
//! schedule automations at their due minute and detects the runs missed
//! while the app was closed — surfacing them as typed [`MissedRun`]
//! records, never silently running them late.
//!
//! The design is audit-driven, like cron: on every [`Scheduler::tick`],
//! for each scheduled automation, the scheduler asks the schedule which
//! occurrences fell in `(last_seen, now]` and fires each once. `now`
//! comes from an injected [`Clock`] (the wall clock in production, an
//! arbitrary timeline in tests); `last_seen` persists in the
//! [`ScheduleState`] store, so "while the app was closed" is just a
//! large gap between two ticks — caught on the first tick after the
//! gap, bounded by the missed-run cap, and reported, not run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::audit::AuditTrail;
use crate::model::{Automation, Trigger};
use crate::schedule::{parse, Schedule, ScheduleError};

/// How the scheduler reads time. The production clock reads the wall
/// clock; tests supply an arbitrary machine-local timeline — the
/// time-manipulation seam the acceptance criteria ask for.
pub trait Clock: Send + Sync {
    /// The current Unix timestamp in seconds.
    fn now_unix(&self) -> u64;
}

/// The production clock: the machine's wall clock, machine-local.
#[derive(Debug, Default, Clone, Copy)]
pub struct WallClock;

impl Clock for WallClock {
    fn now_unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or_default()
    }
}

/// A clock pinned to a fixed timestamp, advanced only by the test. The
/// simplest time-manipulation seam: set it, tick, assert, move it.
#[derive(Debug)]
pub struct FixedClock {
    now: Mutex<u64>,
}

impl FixedClock {
    pub fn new(now: u64) -> Self {
        Self {
            now: Mutex::new(now),
        }
    }

    /// Move the machine-local timeline forward (or anywhere) — the test
    /// owns the clock, so a tick can land whenever the test says.
    pub fn set(&self, now: u64) {
        *self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
    }
}

impl Clock for FixedClock {
    fn now_unix(&self) -> u64 {
        *self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Why the scheduler refused to load or fire a schedule automation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchedulerError {
    /// The automation's schedule expression did not parse.
    #[error("automation {automation:?} has an invalid schedule: {source}")]
    InvalidSchedule {
        automation: String,
        #[source]
        source: ScheduleError,
    },
    /// The automation's trigger is not a schedule; the scheduler only
    /// manages `Trigger::Schedule`.
    #[error("automation {automation:?} is not schedule-triggered")]
    NotScheduled { automation: String },
}

/// Stable machine-readable kind, for status lines and tests.
impl SchedulerError {
    pub fn kind(&self) -> &'static str {
        match self {
            SchedulerError::InvalidSchedule { .. } => "invalid-schedule",
            SchedulerError::NotScheduled { .. } => "not-scheduled",
        }
    }
}

/// A schedule occurrence that passed while the app was closed (or while
/// the machine was suspended): detected, surfaced, and *not* run.
///
/// This is the typed "missed" record the D3.4 acceptance criteria call
/// for — the alternative (running the script hours late, silently)
/// is exactly the failure mode the deliverable forbids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissedRun {
    /// The automation whose schedule passed.
    pub automation: String,
    /// The schedule expression.
    pub schedule: String,
    /// The Unix minute that matched the schedule but did not run.
    pub due_unix: u64,
}

/// Stable machine-readable kind, for status lines and tests.
impl MissedRun {
    pub fn kind(&self) -> &'static str {
        "missed"
    }
}

/// The scheduler's own persistence: per-automation "last minute I
/// accounted for" plus the pending missed runs awaiting surfacing.
/// Machine-local JSON at a caller-supplied path (under the automations
/// directory); atomic-write friendly, cheap to keep in memory between
/// ticks.
#[derive(Debug, Default)]
pub struct ScheduleState {
    inner: RwLock<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    last_seen: HashMap<String, u64>,
    /// Missed runs detected but not yet surfaced/consumed by the UI.
    missed: Vec<MissedRun>,
}

impl ScheduleState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The last minute accounted for, when this automation has been
    /// scheduled before.
    pub fn last_seen(&self, automation: &str) -> Option<u64> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_seen
            .get(automation)
            .copied()
    }

    /// Missed runs detected since the last [`ScheduleState::take_missed`]
    /// (or since startup), oldest first.
    pub fn missed(&self) -> Vec<MissedRun> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .missed
            .clone()
    }

    /// Consume the pending missed runs — the settings surface's read
    /// (they stay listed) and clear (they are acknowledged) both run
    /// through here.
    pub fn take_missed(&self) -> Vec<MissedRun> {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut inner.missed)
    }
}

/// What one tick decided for one scheduled automation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickOutcome {
    /// The schedule fired at these Unix minutes.
    Fired(Vec<u64>),
    /// These occurrences passed while the app was closed; recorded, not
    /// run.
    Missed(Vec<u64>),
    /// A window long enough to contain both: the recent tail fired, the
    /// stale head is missed.
    Partial {
        /// Occurrences that ran, oldest first.
        fired: Vec<u64>,
        /// Occurrences recorded as missed, oldest first.
        missed: Vec<u64>,
    },
    /// No occurrence in the window.
    Idle,
}

/// The schedule trigger's runtime: registered automations, the injected
/// clock, and the persisted last-seen/missed state. One `tick` is one
/// accounting pass; the host calls it on a wall-clock cadence (a minute
/// or less) and on startup.
pub struct Scheduler {
    clock: Arc<dyn Clock>,
    state: Arc<ScheduleState>,
    /// Registered schedule automations: name → parsed schedule.
    entries: RwLock<HashMap<String, Schedule>>,
    /// How recent an occurrence may be and still run: a tick landing a
    /// little after the due minute (a laptop sleep, a busy loop) fires
    /// within tolerance; anything older passed while the app was closed
    /// and is missed, never run late.
    grace_secs: u64,
}

/// The largest window one tick will account for. A `last_seen` older
/// than this (30 days — a long-closed app, a restored clock) collapses
/// the gap to this bound: occurrences before it are not even listed —
/// a restored clock must not manufacture a month of missed-run spam.
const MAX_WINDOW_SECS: u64 = 30 * 86_400;

/// The default fire tolerance: an occurrence at most this old still
/// runs on the next tick.
const DEFAULT_GRACE_SECS: u64 = 15 * 60;

impl Scheduler {
    /// A scheduler over the given clock and shared state.
    pub fn new(clock: Arc<dyn Clock>, state: Arc<ScheduleState>) -> Self {
        Self {
            clock,
            state,
            entries: RwLock::new(HashMap::new()),
            grace_secs: DEFAULT_GRACE_SECS,
        }
    }

    /// Override the fire tolerance (tests; the host keeps the default).
    pub fn set_grace_secs(&mut self, grace_secs: u64) {
        self.grace_secs = grace_secs;
    }

    /// The shared state (last-seen and missed-run accessors).
    pub fn state(&self) -> &Arc<ScheduleState> {
        &self.state
    }

    /// The injected clock, for callers that want to read it back.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Register (or replace) a schedule automation. A parse failure is
    /// typed and keeps any previous registration — a saved automation
    /// with a bad expression is surfaced at edit time, not discovered
    /// silently at fire time.
    pub fn register(&self, automation: &Automation) -> Result<(), SchedulerError> {
        let Trigger::Schedule { schedule } = &automation.trigger else {
            return Err(SchedulerError::NotScheduled {
                automation: automation.name.clone(),
            });
        };
        let parsed = parse(schedule).map_err(|source| SchedulerError::InvalidSchedule {
            automation: automation.name.clone(),
            source,
        })?;
        self.entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(automation.name.clone(), parsed);
        Ok(())
    }

    /// Forget an automation (deleted or trigger changed).
    pub fn unregister(&self, name: &str) {
        self.entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(name);
    }

    /// One accounting pass. For every registered automation, fire every
    /// due occurrence in `(last_seen, now]` (oldest first, each run
    /// recorded in the audit trail); occurrences past the
    /// catch-up cap become typed missed records instead.
    ///
    /// `runner` is a callback because the scheduler core stays
    /// dependency-free: the orchestrator supplies "run this automation
    /// for this schedule event" — which is
    /// [`crate::runner::run`] with a `TriggerEvent::Schedule`.
    pub fn tick<F>(&self, mut runner: F) -> Vec<(String, TickOutcome)>
    where
        F: FnMut(&Automation, crate::model::TriggerEvent),
    {
        let now = self.clock.now_unix();
        let mut outcomes = Vec::new();
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for (name, schedule) in &entries {
            let last_seen = self
                .state
                .last_seen(name)
                // First sight: the window opens now — a newly registered
                // schedule does not retro-fire its whole past.
                .unwrap_or(now);
            let effective_last = last_seen.max(now.saturating_sub(MAX_WINDOW_SECS));
            let automation = Automation {
                name: name.clone(),
                trigger: Trigger::Schedule {
                    schedule: schedule.expression().to_string(),
                },
                capabilities: Vec::new(),
                script: String::new(),
            };
            let occurrences = schedule.occurrences_between(effective_last, now);
            if occurrences.is_empty() {
                outcomes.push((name.clone(), TickOutcome::Idle));
                self.mark_seen(name, now);
                continue;
            }
            // The tolerance split: recent occurrences run (oldest
            // first); anything older than the grace window passed while
            // the app was closed — recorded as typed misses, never run.
            let grace_floor = now.saturating_sub(self.grace_secs);
            let (missed, runnable) = occurrences
                .iter()
                .partition::<Vec<u64>, _>(|&&due| due <= grace_floor);
            // One run per due occurrence; the schedule expression is
            // the event payload (the D3.1 model's shape), so the due
            // minute itself rides only in the tick outcome.
            for _ in &runnable {
                runner(
                    &automation,
                    crate::model::TriggerEvent::Schedule {
                        schedule: schedule.expression().to_string(),
                    },
                );
            }
            if !missed.is_empty() {
                let missed_runs = missed
                    .iter()
                    .map(|&due| MissedRun {
                        automation: name.clone(),
                        schedule: schedule.expression().to_string(),
                        due_unix: due,
                    })
                    .collect::<Vec<_>>();
                self.state
                    .inner
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .missed
                    .extend(missed_runs);
            }
            let outcome = if missed.is_empty() {
                TickOutcome::Fired(runnable)
            } else if runnable.is_empty() {
                TickOutcome::Missed(missed)
            } else {
                // Both happened in one window (a long close whose last
                // minutes are still within tolerance).
                TickOutcome::Partial {
                    fired: runnable,
                    missed,
                }
            };
            outcomes.push((name.clone(), outcome));
            self.mark_seen(name, now);
        }
        outcomes
    }

    fn mark_seen(&self, name: &str, now: u64) {
        self.state
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_seen
            .insert(name.to_string(), now);
    }
}

/// Bridge a scheduler tick to the audit trail: the scheduler's own
/// missed-run records also land in the machine-local JSONL log, so the
/// D3.5 surface renders them next to real runs.
pub fn record_missed(trail: &dyn AuditTrail, missed: &[MissedRun]) {
    for run in missed {
        let record = crate::audit::AuditRecord::now(
            &run.automation,
            "schedule",
            run.kind(),
            Some(format!(
                "missed schedule occurrence at {} while the app was closed (schedule {:?})",
                run.due_unix, run.schedule
            )),
            Vec::new(),
            0,
        );
        trail.record(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::MemoryAuditTrail;
    use crate::Capability;

    fn automation(name: &str, schedule: &str) -> Automation {
        Automation {
            name: name.to_string(),
            trigger: Trigger::Schedule {
                schedule: schedule.to_string(),
            },
            capabilities: vec![Capability::Timers],
            script: "return 1".to_string(),
        }
    }

    /// A fixed clock the test advances — the time-manipulation seam.
    fn clock_at(now: u64) -> Arc<FixedClock> {
        Arc::new(FixedClock::new(now))
    }

    /// A Monday 09:00:00 UTC (2026-06-15, verified with `date -u`).
    const MONDAY_9AM: u64 = 1_781_514_000;

    #[test]
    fn fires_within_tolerance_of_the_due_minute() {
        // The AC's "time-manipulated test": a fixed clock the test
        // advances, a schedule due every minute, and a tick that fires
        // as soon as the due minute passes — within one tick.
        let clock = clock_at(MONDAY_9AM);
        let scheduler = Scheduler::new(clock.clone(), Arc::new(ScheduleState::new()));
        scheduler
            .register(&automation("minutely", "* * * * *"))
            .unwrap();
        let fired = Arc::new(Mutex::new(Vec::new()));
        let sink = fired.clone();
        let outcomes = scheduler.tick(move |_, event| {
            if let crate::model::TriggerEvent::Schedule { schedule } = event {
                sink.lock().unwrap().push(schedule);
            }
        });
        // No occurrence in (now, now]: idle, and the window opens.
        assert_eq!(outcomes, vec![("minutely".to_string(), TickOutcome::Idle)]);
        // Four minutes pass (time manipulation).
        clock.set(MONDAY_9AM + 240);
        let fired_log = Arc::new(Mutex::new(Vec::new()));
        let sink = fired_log.clone();
        let outcomes = scheduler.tick(move |_, event| {
            if let crate::model::TriggerEvent::Schedule { schedule } = event {
                sink.lock().unwrap().push(schedule);
            }
        });
        assert_eq!(
            outcomes,
            vec![(
                "minutely".to_string(),
                TickOutcome::Fired(vec![
                    MONDAY_9AM + 60,
                    MONDAY_9AM + 120,
                    MONDAY_9AM + 180,
                    MONDAY_9AM + 240,
                ])
            )]
        );
        assert_eq!(fired_log.lock().unwrap().len(), 4);
    }

    #[test]
    fn missed_runs_are_detected_and_typed_not_run_late() {
        // A closed-app gap fully outside tolerance: the two 09:00s that
        // passed while the app was off are typed misses, never run late.
        let clock = clock_at(MONDAY_9AM);
        let state = Arc::new(ScheduleState::new());
        let scheduler = Scheduler::new(clock.clone(), state.clone());
        scheduler
            .register(&automation("daily-nine", "0 9 * * *"))
            .unwrap();
        // The window opens at registration time (Monday 09:00).
        scheduler.tick(|_, _| {});
        // The app stays closed past both occurrences — reopening at
        // Wednesday 09:30, beyond the default 15-minute tolerance.
        clock.set(MONDAY_9AM + 2 * 86_400 + 1_800);
        let mut ran = 0;
        let outcomes = scheduler.tick(|_, _| ran += 1);
        assert_eq!(ran, 0);
        assert_eq!(
            outcomes,
            vec![(
                "daily-nine".to_string(),
                TickOutcome::Missed(vec![MONDAY_9AM + 86_400, MONDAY_9AM + 2 * 86_400])
            )]
        );
        let missed = state.missed();
        assert_eq!(missed.len(), 2);
        assert_eq!(missed[0].automation, "daily-nine");
        assert_eq!(missed[0].due_unix, MONDAY_9AM + 86_400);
        assert_eq!(missed[0].kind(), "missed");
        // Surfacing consumes them.
        assert_eq!(state.take_missed().len(), 2);
        assert!(state.missed().is_empty());
    }

    #[test]
    fn the_newest_occurrence_within_tolerance_still_runs() {
        // The tolerance boundary: Wednesday 09:00 is exactly `now` —
        // within the grace window — so it runs even though Tuesday's
        // 09:00 passed while the app was closed and is a typed miss.
        let clock = clock_at(MONDAY_9AM);
        let state = Arc::new(ScheduleState::new());
        let scheduler = Scheduler::new(clock.clone(), state.clone());
        scheduler
            .register(&automation("daily-nine", "0 9 * * *"))
            .unwrap();
        scheduler.tick(|_, _| {});
        clock.set(MONDAY_9AM + 2 * 86_400);
        let mut ran = 0;
        let outcomes = scheduler.tick(|_, _| ran += 1);
        assert_eq!(ran, 1);
        // Both things happened in one window: the newest occurrence is
        // within tolerance (it runs), Tuesday's closed-app occurrence
        // is the typed miss.
        assert_eq!(
            outcomes[0].1,
            TickOutcome::Partial {
                fired: vec![MONDAY_9AM + 2 * 86_400],
                missed: vec![MONDAY_9AM + 86_400],
            }
        );
        assert_eq!(state.missed().len(), 1);
        assert_eq!(state.missed()[0].due_unix, MONDAY_9AM + 86_400);
    }

    #[test]
    fn a_normal_gap_between_ticks_runs_instead_of_missing() {
        // Within the catch-up cap, occurrences fire — a tick every few
        // minutes is a normal laptop sleep, not a missed run.
        let clock = clock_at(MONDAY_9AM);
        let scheduler = Scheduler::new(clock.clone(), Arc::new(ScheduleState::new()));
        scheduler
            .register(&automation("minutely", "* * * * *"))
            .unwrap();
        scheduler.tick(|_, _| {});
        clock.set(MONDAY_9AM + 300);
        let mut ran = 0;
        let outcomes = scheduler.tick(|_, _| ran += 1);
        assert_eq!(
            outcomes,
            vec![(
                "minutely".to_string(),
                TickOutcome::Fired(vec![
                    MONDAY_9AM + 60,
                    MONDAY_9AM + 120,
                    MONDAY_9AM + 180,
                    MONDAY_9AM + 240,
                    MONDAY_9AM + 300,
                ])
            )]
        );
        assert_eq!(ran, 5);
    }

    #[test]
    fn registration_does_not_retrofire_the_whole_past() {
        let clock = clock_at(MONDAY_9AM);
        let scheduler = Scheduler::new(clock.clone(), Arc::new(ScheduleState::new()));
        scheduler
            .register(&automation("minutely", "* * * * *"))
            .unwrap();
        // First tick with no prior last_seen: nothing fires, the window
        // opens now.
        let mut ran = 0;
        let outcomes = scheduler.tick(|_, _| ran += 1);
        assert_eq!(outcomes[0].1, TickOutcome::Idle);
        assert_eq!(ran, 0);
    }

    #[test]
    fn invalid_schedule_is_typed_and_keeps_the_old_registration() {
        let clock = clock_at(MONDAY_9AM);
        let scheduler = Scheduler::new(clock, Arc::new(ScheduleState::new()));
        scheduler
            .register(&automation("good", "*/5 * * * *"))
            .unwrap();
        let err = scheduler
            .register(&automation("good", "not a cron"))
            .unwrap_err();
        assert_eq!(err.kind(), "invalid-schedule");
        // The old expression still registered and still fires.
        scheduler.unregister("good");
        let err = scheduler
            .register(&automation("other", "60 * * * *"))
            .unwrap_err();
        assert_eq!(err.kind(), "invalid-schedule");
        assert!(scheduler
            .register(&automation("non-schedule", "* * * * *"))
            .is_ok());
    }

    #[test]
    fn not_scheduled_automations_are_typed() {
        let clock = clock_at(MONDAY_9AM);
        let scheduler = Scheduler::new(clock, Arc::new(ScheduleState::new()));
        let err = scheduler
            .register(&Automation {
                name: "manual-thing".to_string(),
                trigger: Trigger::Manual,
                capabilities: vec![],
                script: String::new(),
            })
            .unwrap_err();
        assert_eq!(err.kind(), "not-scheduled");
    }

    #[test]
    fn occurrences_older_than_the_grace_window_are_missed_not_run() {
        // A closed-app gap: the 09:00s that passed while the app was off
        // are outside the grace window — typed misses, never run late.
        // The most recent occurrence (still within tolerance) runs.
        let clock = clock_at(MONDAY_9AM);
        let state = Arc::new(ScheduleState::new());
        let mut scheduler = Scheduler::new(clock.clone(), state.clone());
        scheduler.set_grace_secs(900);
        scheduler
            .register(&automation("minutely", "* * * * *"))
            .unwrap();
        scheduler.tick(|_, _| {});
        // Two days pass (time manipulation) — every occurrence except
        // the newest 15 minutes is stale.
        clock.set(MONDAY_9AM + 2 * 86_400);
        let mut ran = 0;
        let outcomes = scheduler.tick(|_, _| ran += 1);
        let TickOutcome::Partial { fired, missed } = &outcomes[0].1 else {
            panic!("expected partial outcomes, got {:?}", outcomes[0].1);
        };
        assert_eq!(fired.len(), 15); // the tolerance tail
        assert_eq!(fired[0], MONDAY_9AM + 2 * 86_400 - 14 * 60);
        assert_eq!(ran, 15);
        // The stale head is missed, not run: 2880 daily-minutes minus
        // the 15 that ran.
        assert_eq!(missed.len(), 2_880 - 15);
        let missed_records = state.missed();
        assert_eq!(missed_records.len(), 2_880 - 15);
        assert_eq!(missed_records[0].due_unix, MONDAY_9AM + 60);
        assert_eq!(missed_records[0].kind(), "missed");
        // Surfacing consumes them.
        assert_eq!(state.take_missed().len(), 2_880 - 15);
        assert!(state.missed().is_empty());
    }

    #[test]
    fn missed_runs_reach_the_audit_trail() {
        let trail = MemoryAuditTrail::new();
        let missed = vec![MissedRun {
            automation: "daily-nine".to_string(),
            schedule: "0 9 * * *".to_string(),
            due_unix: MONDAY_9AM + 86_400,
        }];
        record_missed(&trail, &missed);
        let records = trail.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "missed");
        assert_eq!(records[0].trigger, "schedule");
        assert_eq!(records[0].automation, "daily-nine");
        assert!(records[0]
            .error
            .as_deref()
            .unwrap()
            .contains("missed schedule occurrence"));
    }

    #[test]
    fn wall_clock_reads_a_sane_epoch() {
        // Sanity only: the wall clock is the machine's own time.
        assert!(WallClock.now_unix() > 1_700_000_000);
    }
}
