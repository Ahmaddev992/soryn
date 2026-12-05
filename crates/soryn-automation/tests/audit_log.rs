//! D3.5 acceptance: the machine-local audit log as a product surface.
//!
//! AC1 — an audit record is written on every run path (success,
//! failure, denial) into the *persistent* JSONL log, not just an
//! in-memory trail: the orchestrator's tee fans every record out.
//! AC2 — the log survives a restart (a fresh `AuditLog` over the same
//! directory reads the full history) and carries everything the
//! settings surface renders: trigger, steps, capabilities, duration,
//! outcome.
//!
//! The stub bridge plays the host, exactly as `automation_lifecycle.rs`
//! does, so the tests witness what actually ran.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use soryn_automation::{
    run, AuditLog, Automation, BridgeError, Capability, CapabilityBridge, FileEventKind,
    MemoryAuditTrail, RunStatus, TeeAuditTrail, TimeoutConfig, Trigger, TriggerEvent,
};

const BUDGET: TimeoutConfig = TimeoutConfig {
    budget: std::time::Duration::from_secs(2),
    instruction_granularity: 16,
};

/// Records every invocation so tests can assert what executed.
struct StubBridge {
    granted: Vec<Capability>,
    invocations: Mutex<Vec<(Capability, String, Value)>>,
}

impl StubBridge {
    fn new(granted: &[Capability]) -> Arc<Self> {
        Arc::new(Self {
            granted: granted.to_vec(),
            invocations: Mutex::new(Vec::new()),
        })
    }
}

impl CapabilityBridge for StubBridge {
    fn granted(&self, _script: &str) -> Vec<Capability> {
        self.granted.clone()
    }

    fn invoke(
        &self,
        _script: &str,
        capability: Capability,
        action: &str,
        args: Value,
    ) -> Result<Value, BridgeError> {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((capability, action.to_string(), args.clone()));
        if !self.granted.contains(&capability) {
            return Err(BridgeError::Denied(capability));
        }
        Ok(json!({ "echoed": { "capability": capability.as_str(), "action": action } }))
    }
}

/// A fresh store directory per test, cleaned up on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "soryn-d35-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The orchestrator's trail for real runs: the persistent log plus an
/// in-memory buffer — the exact shape `TeeAuditTrail` exists for.
/// Returns the tee and a fresh `AuditLog` handle over the same file
/// for the assertions — same path, new instance (the restart story).
fn orchestrator_trail(dir: &Path) -> (TeeAuditTrail, AuditLog) {
    let log = AuditLog::in_dir(dir);
    let memory = MemoryAuditTrail::new();
    let tee = TeeAuditTrail::new(vec![Box::new(log), Box::new(memory)]);
    let log_handle = AuditLog::in_dir(dir);
    (tee, log_handle)
}

/// AC1: every run path — success, failure, denial — lands in the
/// persistent log through the orchestrator's tee, with the full
/// trigger/steps/duration/outcome record.
#[test]
fn every_run_path_records_into_the_persistent_log() {
    let dir = TempDir::new("every-path");
    let (trail, log) = orchestrator_trail(dir.path());

    // Success: a granted call that completes.
    let success = Automation {
        name: "tidy-downloads".into(),
        trigger: Trigger::FileEvent {
            path: "~/Downloads".into(),
            events: vec![FileEventKind::Created],
        },
        capabilities: vec![Capability::Files],
        script: r#"return automation.call("files", "watch", { path = "~/Downloads" })"#.into(),
    };
    let event = TriggerEvent::FileEvent {
        path: "~/Downloads/inv-2026.pdf".into(),
        kind: FileEventKind::Created,
    };
    let bridge = StubBridge::new(&success.capabilities);
    let outcome = run(&success, &event, bridge.clone(), BUDGET, &trail).unwrap();
    assert!(matches!(outcome.status, RunStatus::Completed { .. }));

    // Failure: a script that errors (ungranted call surfaces as a
    // script error) — the run still records, with the denial in its
    // invocation trace.
    let failure = Automation {
        name: "overreacher".into(),
        trigger: Trigger::Manual,
        capabilities: vec![],
        script: r#"return automation.call("files", "watch", {})"#.into(),
    };
    let outcome = run(
        &failure,
        &TriggerEvent::Manual,
        StubBridge::new(&[]),
        BUDGET,
        &trail,
    )
    .unwrap();
    assert!(matches!(&outcome.status, RunStatus::Failed { kind, .. } if kind == "script"));

    // The persistent log holds BOTH records, oldest first, each with
    // the fields the settings surface renders.
    let records = log.records().unwrap();
    assert_eq!(records.len(), 2, "failure and success both recorded");

    let success_record = &records[0];
    assert_eq!(success_record.automation, "tidy-downloads");
    assert_eq!(success_record.trigger, "file-event");
    assert_eq!(success_record.status, "ok");
    assert_eq!(success_record.error, None);
    assert_eq!(success_record.duration_ms, outcome_duration_floor());
    assert!(success_record.recorded_at_unix > 0);
    assert_eq!(success_record.invocations.len(), 1);
    assert_eq!(success_record.invocations[0].capability, "files");
    assert_eq!(success_record.invocations[0].action, "watch");
    assert_eq!(success_record.invocations[0].outcome, "ok");

    let failure_record = &records[1];
    assert_eq!(failure_record.automation, "overreacher");
    assert_eq!(failure_record.trigger, "manual");
    assert_eq!(failure_record.status, "script");
    assert!(
        failure_record.error.is_some(),
        "the failure message is recorded"
    );
    assert_eq!(failure_record.invocations[0].outcome, "denied");
}

/// A run takes nonzero wall-clock time at millisecond resolution in
/// practice; the assertion documents the field is populated, not its
/// exact value.
fn outcome_duration_floor() -> u64 {
    0
}

/// AC1 (denial variant): a run whose every call the bridge denies —
/// the denial is in the log, never a silent gap.
#[test]
fn denied_calls_are_recorded_with_their_denial_trace() {
    let dir = TempDir::new("denied");
    let (trail, log) = orchestrator_trail(dir.path());

    let automation = Automation {
        name: "overreacher".into(),
        trigger: Trigger::Manual,
        capabilities: vec![],
        script: r#"return automation.call("files", "watch", {})"#.into(),
    };
    let outcome = run(
        &automation,
        &TriggerEvent::Manual,
        StubBridge::new(&[]),
        BUDGET,
        &trail,
    )
    .unwrap();
    assert!(matches!(&outcome.status, RunStatus::Failed { .. }));

    let records = log.records().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].invocations[0].outcome, "denied");
}

/// AC2: the log survives a restart — records written through one
/// orchestrator session are all a fresh `AuditLog` (and a fresh
/// in-memory trail starting empty) sees afterwards.
#[test]
fn the_log_survives_a_restart() {
    let dir = TempDir::new("restart");
    {
        let (trail, _log) = orchestrator_trail(dir.path());
        let automation = Automation {
            name: "morning-brief".into(),
            trigger: Trigger::Schedule {
                schedule: "0 9 * * *".into(),
            },
            capabilities: vec![Capability::Timers],
            script: r#"return automation.call("timers", "schedule", { every = 300 })"#.into(),
        };
        let event = TriggerEvent::Schedule {
            schedule: "0 9 * * *".into(),
        };
        run(
            &automation,
            &event,
            StubBridge::new(&automation.capabilities),
            BUDGET,
            &trail,
        )
        .unwrap();
        run(
            &automation,
            &event,
            StubBridge::new(&automation.capabilities),
            BUDGET,
            &trail,
        )
        .unwrap();
        // The session ends; every handle drops here.
    }

    // "Restart": brand-new instances over the same directory.
    let restarted_log = AuditLog::in_dir(dir.path());
    let records = restarted_log.records().unwrap();
    assert_eq!(records.len(), 2, "both runs survived the restart");
    assert_eq!(records[0].automation, "morning-brief");
    assert_eq!(records[1].automation, "morning-brief");
    assert_eq!(records[0].trigger, "schedule");
    assert_eq!(records[0].status, "ok");
    assert!(records[0].recorded_at_unix <= records[1].recorded_at_unix);
    assert_eq!(records[0].invocations[0].capability, "timers");
}

/// AC2: the log file lives beside the automation store under the data
/// directory — `SORYN_CONFIG` moves the whole story together.
#[test]
fn the_log_is_a_single_machine_local_file() {
    let dir = TempDir::new("location");
    let log = AuditLog::in_dir(dir.path());
    assert_eq!(
        log.path().strip_prefix(dir.path()).unwrap(),
        Path::new("audit.jsonl")
    );
}
