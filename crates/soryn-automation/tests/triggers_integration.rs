//! End-to-end trigger wiring (D3.4): scheduler ticks and watch events
//! flowing through the real [`runner::run`] gate into the audit trail.
//!
//! The unit tests own the pieces; this suite owns the seams — the exact
//! shape the orchestrator (D3.2/D3.5 surfaces) will call:
//!
//! schedule tick → `TriggerEvent::Schedule` → `runner::run` → audit
//! watch event → `route` → `TriggerEvent::FileEvent` → `runner::run` → audit
//!
//! The file-event leg doubles as the AC's policy test at the runner
//! level: an event outside the automation's declared folder scope never
//! produces a run — the router skips it, and even a hand-built
//! `TriggerEvent` for that path is a typed `TriggerMismatch` at the
//! runner's own gate.

use std::sync::Arc;

use soryn_automation::{
    route, run, AuditLog, Capability, FileEventKind, FixedClock, MemoryAuditTrail, ScheduleState,
    Scheduler, Trigger, TriggerEvent, WatchEvent,
};

const MONDAY_9AM: u64 = 1_781_514_000; // 2026-06-15, verified with `date -u`

fn file_automation(name: &str, path: &str) -> soryn_automation::Automation {
    soryn_automation::Automation {
        name: name.to_string(),
        trigger: Trigger::FileEvent {
            path: path.to_string(),
            events: vec![FileEventKind::Created],
        },
        capabilities: vec![Capability::Ui],
        script: r#"return automation.call("ui", "notify", { text = "a file landed" })"#.to_string(),
    }
}

/// A bridge granting everything the test automations declare.
#[derive(Debug, Default)]
struct AllGranted;

impl soryn_automation::CapabilityBridge for AllGranted {
    fn granted(&self, _script: &str) -> Vec<soryn_automation::Capability> {
        vec![Capability::Files, Capability::Timers, Capability::Ui]
    }

    fn invoke(
        &self,
        _script: &str,
        capability: soryn_automation::Capability,
        action: &str,
        _args: serde_json::Value,
    ) -> Result<serde_json::Value, soryn_automation::BridgeError> {
        match (capability, action) {
            (Capability::Ui, "notify") => Ok(serde_json::json!({"notified": true})),
            (Capability::Timers, "schedule") => Ok(serde_json::json!({"scheduled": true})),
            _ => Err(soryn_automation::BridgeError::UnknownAction {
                capability,
                action: action.to_string(),
            }),
        }
    }
}

#[test]
fn a_due_schedule_runs_through_the_real_gate_and_audits() {
    let clock: Arc<FixedClock> = Arc::new(FixedClock::new(MONDAY_9AM));
    let scheduler = Scheduler::new(clock.clone(), Arc::new(ScheduleState::new()));
    let automation = soryn_automation::Automation {
        name: "minutely-report".to_string(),
        trigger: Trigger::Schedule {
            schedule: "* * * * *".to_string(),
        },
        capabilities: vec![Capability::Timers],
        script: r#"return automation.call("timers", "schedule", { every = 300 })"#.to_string(),
    };
    scheduler.register(&automation).unwrap();
    scheduler.tick(|_, _| {}); // open the window

    let trail = MemoryAuditTrail::new();
    clock.set(MONDAY_9AM + 120);
    let mut outcomes = Vec::new();
    scheduler.tick(|automation, event| {
        let outcome = run(
            automation,
            &event,
            Arc::new(AllGranted),
            soryn_automation::TimeoutConfig::default(),
            &trail,
        )
        .expect("the schedule event matches the declared trigger");
        outcomes.push(outcome);
    });
    // Two minutes passed: two runs, both completed, both audited.
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes
        .iter()
        .all(|o| matches!(o.status, soryn_automation::RunStatus::Completed { .. })));
    let records = trail.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].status, "ok");
    assert_eq!(records[0].trigger, "schedule");
    assert_eq!(records[0].automation, "minutely-report");
}

#[test]
fn a_file_event_runs_only_inside_the_declared_folder_scope() {
    let automation = file_automation("tidy-downloads", "~/Downloads");
    let trail = MemoryAuditTrail::new();
    let bridge = Arc::new(AllGranted);

    // Inside the declared scope: the router fires it and the real gate
    // runs it, audited.
    let event = WatchEvent {
        path: "~/Downloads/report.pdf".to_string(),
        action: "created".to_string(),
    };
    let (fired, skipped) = route(&event, std::slice::from_ref(&automation));
    assert_eq!(fired.len(), 1);
    assert!(skipped.is_empty());
    let (_name, trigger_event) = &fired[0];
    let outcome = run(
        &automation,
        trigger_event,
        bridge.clone(),
        soryn_automation::TimeoutConfig::default(),
        &trail,
    )
    .expect("in-scope events pass the runner's own gate");
    assert!(matches!(
        outcome.status,
        soryn_automation::RunStatus::Completed { .. }
    ));

    // Outside the declared scope: the router never fires it — no run,
    // no audit record, and the typed skip names the scope refusal.
    let outside = WatchEvent {
        path: "~/Documents/diary.txt".to_string(),
        action: "created".to_string(),
    };
    let (fired, skipped) = route(&outside, std::slice::from_ref(&automation));
    assert!(fired.is_empty());
    assert_eq!(skipped[0].1.kind(), "outside-scope");

    // Defense in depth: even a hand-built TriggerEvent for the
    // out-of-scope path is refused by the runner's own gate.
    let forced = TriggerEvent::FileEvent {
        path: "~/Documents/diary.txt".to_string(),
        kind: FileEventKind::Created,
    };
    let mismatch = run(
        &automation,
        &forced,
        bridge,
        soryn_automation::TimeoutConfig::default(),
        &trail,
    )
    .unwrap_err();
    assert_eq!(mismatch.kind(), "trigger-mismatch");

    // The trail holds exactly the one legitimate run.
    assert_eq!(trail.records().len(), 1);
    assert_eq!(trail.records()[0].status, "ok");
}

#[test]
fn missed_schedules_surface_in_the_jsonl_audit_log() {
    // The D3.5 surface reads AuditLog.records(); a closed-app gap lands
    // there as a typed "missed" record, next to real runs.
    let dir = std::env::temp_dir().join(format!(
        "soryn-d34-triggers-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let clock: Arc<FixedClock> = Arc::new(FixedClock::new(MONDAY_9AM));
    let state = Arc::new(ScheduleState::new());
    let scheduler = Scheduler::new(clock.clone(), state.clone());
    scheduler
        .register(&soryn_automation::Automation {
            name: "daily-nine".to_string(),
            trigger: Trigger::Schedule {
                schedule: "0 9 * * *".to_string(),
            },
            capabilities: vec![],
            script: "return 1".to_string(),
        })
        .unwrap();
    scheduler.tick(|_, _| {});
    clock.set(MONDAY_9AM + 2 * 86_400 + 1_800);

    let trail = AuditLog::in_dir(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    scheduler.tick(|_, _| {});
    let missed = state.take_missed();
    assert_eq!(missed.len(), 2);
    soryn_automation::record_missed(&trail, &missed);

    let records = trail.records().unwrap();
    assert_eq!(records.len(), 2);
    assert!(records
        .iter()
        .all(|record| record.status == "missed" && record.trigger == "schedule"));

    std::fs::remove_dir_all(&dir).unwrap();
}
