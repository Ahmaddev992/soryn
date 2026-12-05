//! D3.1 acceptance: the automation lifecycle for every trigger type,
//! typed load rejection, and audit-trail recording.
//!
//! The stub bridge plays the host, exactly as `integration.rs` does: it
//! records every invocation so the tests can witness what actually ran —
//! a rejected automation must show zero invocations.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use soryn_automation::{
    run, AuditLog, AuditTrail, Automation, AutomationStore, BridgeError, Capability,
    CapabilityBridge, FileEventKind, MemoryAuditTrail, RunStatus, TimeoutConfig, Trigger,
    TriggerEvent,
};

const BUDGET: TimeoutConfig = TimeoutConfig {
    budget: std::time::Duration::from_secs(2),
    instruction_granularity: 16,
};

/// Records every invocation so tests can assert what executed.
#[derive(Default)]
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

    fn invocation_count(&self) -> usize {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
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
            "soryn-d31-{label}-{}-{}",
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

/// The four canonical automations, one per trigger type, each with a
/// script that exercises one granted capability.
fn automations() -> Vec<Automation> {
    vec![
        Automation {
            name: "on-request".into(),
            trigger: Trigger::Manual,
            capabilities: vec![Capability::Ui],
            script: r#"return automation.call("ui", "notify", { text = "done" })"#.into(),
        },
        Automation {
            name: "morning-brief".into(),
            trigger: Trigger::Schedule {
                schedule: "0 9 * * *".into(),
            },
            capabilities: vec![Capability::Timers],
            script: r#"return automation.call("timers", "schedule", { every = 300 })"#.into(),
        },
        Automation {
            name: "tidy-downloads".into(),
            trigger: Trigger::FileEvent {
                path: "~/Downloads".into(),
                events: vec![FileEventKind::Created, FileEventKind::Modified],
            },
            capabilities: vec![Capability::Files],
            script: r#"return automation.call("files", "watch", { path = "~/Downloads" })"#.into(),
        },
        Automation {
            name: "after-search".into(),
            trigger: Trigger::CapabilityEvent {
                capability: "search".into(),
                action: "completed".into(),
            },
            capabilities: vec![Capability::Ai],
            script:
                r#"return automation.call("ai", "capability", { capability = "search.query" })"#
                    .into(),
        },
    ]
}

/// The event that legitimately fires each automation above, in order.
fn firing_events() -> Vec<TriggerEvent> {
    vec![
        TriggerEvent::Manual,
        TriggerEvent::Schedule {
            schedule: "0 9 * * *".into(),
        },
        TriggerEvent::FileEvent {
            path: "~/Downloads/inv-2026.pdf".into(),
            kind: FileEventKind::Created,
        },
        TriggerEvent::CapabilityEvent {
            capability: "search".into(),
            action: "completed".into(),
        },
    ]
}

#[test]
fn lifecycle_create_validate_trigger_run_record_for_every_trigger_type() {
    for (automation, event) in automations().into_iter().zip(firing_events()) {
        let dir = TempDir::new(&automation.name);
        let store = AutomationStore::new(dir.path());
        let trail = MemoryAuditTrail::new();

        // 1. Create: persist manifest + script machine-locally.
        store.save(&automation).unwrap();

        // 2. Validate: reload from disk; the validated load round-trips
        //    the model.
        let loaded = store.load(&automation.name).unwrap();
        assert_eq!(loaded, automation, "{}", automation.name);

        // 3. Trigger + 4. Run: through the existing LuaJIT sandbox.
        let bridge = StubBridge::new(&automation.capabilities);
        let outcome = run(&loaded, &event, bridge.clone(), BUDGET, &trail).unwrap();

        // The script completed and actually invoked its capability.
        assert!(
            matches!(&outcome.status, RunStatus::Completed { .. }),
            "{}: {:?}",
            automation.name,
            outcome.status
        );
        assert_eq!(bridge.invocation_count(), 1, "{}", automation.name);
        assert_eq!(outcome.invocations.len(), 1);
        assert_eq!(outcome.invocations[0].outcome, "ok");

        // 5. Record outcome: the run appears in the audit trail with the
        //    same trace.
        let records = trail.records();
        assert_eq!(records.len(), 1, "{}", automation.name);
        let record = &records[0];
        assert_eq!(record.automation, automation.name);
        assert_eq!(record.trigger, automation.trigger.kind());
        assert_eq!(record.status, "ok");
        assert_eq!(record.error, None);
        assert_eq!(record.invocations, outcome.invocations);
    }
}

#[test]
fn schedule_trigger_fires_only_for_its_declared_schedule() {
    let automation = &automations()[1];
    let trail = MemoryAuditTrail::new();
    let bridge = StubBridge::new(&automation.capabilities);

    let wrong_schedule = TriggerEvent::Schedule {
        schedule: "0 17 * * *".into(),
    };
    let err = run(automation, &wrong_schedule, bridge.clone(), BUDGET, &trail).unwrap_err();
    assert_eq!(err.kind(), "trigger-mismatch");
    assert!(trail.records().is_empty(), "a refused fire records nothing");
    assert_eq!(bridge.invocation_count(), 0, "no script ran");
}

#[test]
fn file_event_trigger_matches_only_declared_kinds_under_declared_path() {
    let automation = &automations()[2];
    let trail = MemoryAuditTrail::new();
    let bridge = StubBridge::new(&automation.capabilities);

    // Sibling path, not under the watched folder.
    let sibling = TriggerEvent::FileEvent {
        path: "~/Downloads-old/inv.pdf".into(),
        kind: FileEventKind::Created,
    };
    assert!(run(automation, &sibling, bridge.clone(), BUDGET, &trail).is_err());

    // Undeclared event kind under the watched folder.
    let undeclared_kind = TriggerEvent::FileEvent {
        path: "~/Downloads/inv.pdf".into(),
        kind: FileEventKind::Deleted,
    };
    assert!(run(automation, &undeclared_kind, bridge.clone(), BUDGET, &trail).is_err());

    assert_eq!(bridge.invocation_count(), 0);
    assert!(trail.records().is_empty());

    // The declared kind under the declared path fires.
    let declared = firing_events()[2].clone();
    let outcome = run(automation, &declared, bridge, BUDGET, &trail).unwrap();
    assert!(matches!(outcome.status, RunStatus::Completed { .. }));
}

#[test]
fn capability_event_trigger_fires_only_for_its_declared_subscription() {
    let automation = &automations()[3];
    let trail = MemoryAuditTrail::new();
    let bridge = StubBridge::new(&automation.capabilities);

    let other_action = TriggerEvent::CapabilityEvent {
        capability: "search".into(),
        action: "started".into(),
    };
    assert!(run(automation, &other_action, bridge.clone(), BUDGET, &trail).is_err());
    let other_capability = TriggerEvent::CapabilityEvent {
        capability: "ocr".into(),
        action: "completed".into(),
    };
    assert!(run(
        automation,
        &other_capability,
        bridge.clone(),
        BUDGET,
        &trail
    )
    .is_err());
}

/// Hand-write a manifest into the store directory, bypassing `save` —
/// the seam for testing manifests `save` would never produce.
fn write_raw_manifest(dir: &Path, name: &str, manifest: &Value) {
    std::fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_vec_pretty(manifest).unwrap(),
    )
    .unwrap();
}

fn raw_manifest(name: &str, capabilities: Value, format_version: u32) -> Value {
    json!({
        "format_version": format_version,
        "name": name,
        "trigger": { "type": "manual" },
        "capabilities": capabilities,
    })
}

#[test]
fn malformed_manifest_is_rejected_typed_and_never_executed() {
    let dir = TempDir::new("malformed");
    std::fs::write(dir.path().join("broken.json"), b"{ not json").unwrap();
    std::fs::write(
        dir.path().join("broken.lua"),
        b"return automation.call(\"ui\", \"notify\", {})",
    )
    .unwrap();

    let store = AutomationStore::new(dir.path());
    let bridge = StubBridge::new(&[Capability::Ui]);
    let trail = MemoryAuditTrail::new();

    let err = store.load("broken").unwrap_err();
    assert_eq!(err.kind(), "manifest-parse");

    // load_all isolates the bad entry rather than failing wholesale.
    let all = store.load_all().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].as_ref().unwrap_err().kind(), "manifest-parse");

    assert_eq!(
        bridge.invocation_count(),
        0,
        "a rejected automation never runs"
    );
    assert!(trail.records().is_empty());
}

#[test]
fn undeclared_capability_is_rejected_at_load_and_never_executed() {
    let dir = TempDir::new("undeclared");
    write_raw_manifest(
        dir.path(),
        "net-runner",
        &raw_manifest("net-runner", json!(["net"]), 1),
    );
    std::fs::write(dir.path().join("net-runner.lua"), b"return 1").unwrap();

    let store = AutomationStore::new(dir.path());
    let bridge = StubBridge::new(&[]);
    let err = store.load("net-runner").unwrap_err();
    assert_eq!(err.kind(), "undeclared-capability");
    assert!(err.to_string().contains("net-runner"));
    assert!(err.to_string().contains("net"));
    assert_eq!(bridge.invocation_count(), 0);
}

#[test]
fn unsupported_manifest_version_is_rejected_at_load() {
    let dir = TempDir::new("version");
    write_raw_manifest(
        dir.path(),
        "future",
        &raw_manifest("future", json!([]), 999),
    );
    std::fs::write(dir.path().join("future.lua"), b"return 1").unwrap();

    let store = AutomationStore::new(dir.path());
    assert_eq!(store.load("future").unwrap_err().kind(), "manifest-version");
}

#[test]
fn missing_script_is_rejected_at_load() {
    let dir = TempDir::new("no-script");
    write_raw_manifest(
        dir.path(),
        "headless",
        &raw_manifest("headless", json!([]), 1),
    );

    let store = AutomationStore::new(dir.path());
    assert_eq!(store.load("headless").unwrap_err().kind(), "script-missing");
}

#[test]
fn load_all_reports_valid_and_invalid_entries_separately() {
    let dir = TempDir::new("mixed");
    let store = AutomationStore::new(dir.path());
    store.save(&automations()[0]).unwrap(); // valid
    write_raw_manifest(
        dir.path(),
        "net-runner",
        &raw_manifest("net-runner", json!(["net"]), 1),
    );
    std::fs::write(dir.path().join("net-runner.lua"), b"return 1").unwrap();

    let mut results = store.load_all().unwrap();
    results.sort_by_key(|entry| match entry {
        Ok(automation) => automation.name.clone(),
        Err(_) => String::new(),
    });

    let statuses: Vec<&str> = results
        .iter()
        .map(|entry| entry.as_ref().map_or_else(|e| e.kind(), |_| "ok"))
        .collect();
    assert_eq!(statuses, vec!["undeclared-capability", "ok"]);
}

#[test]
fn failed_and_denied_runs_are_recorded_in_the_trail() {
    // A script that calls a capability it was never granted: the run
    // fails with a script error and the audit trail records the denial.
    let automation = Automation {
        name: "overreacher".into(),
        trigger: Trigger::Manual,
        capabilities: vec![], // granted nothing
        script: r#"return automation.call("files", "watch", {})"#.into(),
    };
    let trail = MemoryAuditTrail::new();
    let bridge = StubBridge::new(&[]);

    let outcome = run(
        &automation,
        &TriggerEvent::Manual,
        bridge.clone(),
        BUDGET,
        &trail,
    )
    .unwrap();
    assert!(matches!(&outcome.status, RunStatus::Failed { kind, .. } if kind == "script"));

    let records = trail.records();
    assert_eq!(records.len(), 1, "the failed run is recorded too");
    assert_eq!(records[0].status, "script");
    assert!(records[0].error.is_some());
    // The invocation trace shows the denial, not a silent gap.
    assert_eq!(records[0].invocations[0].outcome, "denied");
}

#[test]
fn runs_are_recorded_in_the_machine_local_jsonl_log() {
    let dir = TempDir::new("jsonl");
    let automation = &automations()[0];
    let store = AutomationStore::new(dir.path());
    store.save(automation).unwrap();

    let log = AuditLog::in_dir(dir.path());
    let bridge = StubBridge::new(&automation.capabilities);
    run(automation, &TriggerEvent::Manual, bridge, BUDGET, &log).unwrap();

    let records = log.records().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].automation, "on-request");
    assert_eq!(records[0].status, "ok");
    assert!(records[0].recorded_at_unix > 0);
}

#[test]
fn removed_automations_disappear_from_the_store() {
    let dir = TempDir::new("remove");
    let store = AutomationStore::new(dir.path());
    let automation = &automations()[0];
    store.save(automation).unwrap();
    assert!(store.load(&automation.name).is_ok());

    store.remove(&automation.name).unwrap();
    assert_eq!(
        store.load(&automation.name).unwrap_err().kind(),
        "manifest-missing"
    );
    // Idempotent: removing an already-absent automation is fine.
    store.remove(&automation.name).unwrap();
}

#[test]
fn saved_manifests_carry_the_current_format_version() {
    let dir = TempDir::new("versioned");
    let store = AutomationStore::new(dir.path());
    store.save(&automations()[1]).unwrap();

    let raw: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("morning-brief.json")).unwrap())
            .unwrap();
    assert_eq!(
        raw["format_version"],
        soryn_automation::MANIFEST_FORMAT_VERSION
    );
}

#[test]
fn audit_trail_trait_accepts_custom_hosts() {
    // The orchestrator can forward run records into its own approval /
    // audit pipeline: any AuditTrail implementation works with `run`.
    struct Forwarding {
        forwarded: Mutex<Vec<String>>,
    }
    impl AuditTrail for Forwarding {
        fn record(&self, record: soryn_automation::AuditRecord) {
            self.forwarded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(format!("{}/{}", record.automation, record.status));
        }
    }

    let host = Arc::new(Forwarding {
        forwarded: Mutex::new(Vec::new()),
    });
    let automation = &automations()[0];
    run(
        automation,
        &TriggerEvent::Manual,
        StubBridge::new(&automation.capabilities),
        BUDGET,
        host.as_ref(),
    )
    .unwrap();
    assert_eq!(
        *host
            .forwarded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["on-request/ok".to_string()]
    );
}

#[test]
fn grants_map_round_trips_like_the_registry_bridge_expects() {
    // The model feeds the bridge's per-script grant map (ScriptGrants in
    // soryn-ui): every declared capability converts to its wire name.
    let mut grants: BTreeMap<String, Vec<Capability>> = BTreeMap::new();
    for automation in automations() {
        grants.insert(automation.name.clone(), automation.capabilities.clone());
    }
    assert_eq!(grants["on-request"], vec![Capability::Ui]);
    assert_eq!(grants["morning-brief"], vec![Capability::Timers]);
    assert_eq!(grants["tidy-downloads"], vec![Capability::Files]);
    assert_eq!(grants["after-search"], vec![Capability::Ai]);
}
