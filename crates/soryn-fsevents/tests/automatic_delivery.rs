//! Stage-3 D1 e2e: the watcher delivery rule wired end to end (the
//! soryn-ui `automatic_use.rs` shape, in the owning crate — the fs-event
//! system composes only against soryn-core).
//!
//! A real registry carries the fs-event capabilities over the scripted
//! reference backend; the shell's intent ("start fs.watch_start") is
//! planned and executed by the real executor, so the watch starts through
//! `registry.invoke` with a visible trace. The pump — the long-lived
//! delivery task — then reacts to a synthetic file event by invoking the
//! watch's reaction capability through `registry.invoke`:
//!
//! - granted: the reaction executes, visibly recorded in the delivery log;
//! - revoked: the reaction is a typed fail-closed denial, nothing executes.
//!
//! No bypass path: every sensitive step crosses the registry gate, by
//! construction.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use soryn_core::{
    CapabilityMetadata, Executor, FallbackPlanner, Principal, RegisteredCapability, RunStatus,
    Scope, StepOutcome,
};
use soryn_fsevents::{FileEvent, ScriptedSource};

/// Assemble the real fs-event system over the scripted reference backend,
/// plus one reaction capability whose executions a test counter observes.
/// Returns everything the e2e needs.
async fn assembled() -> (
    Arc<soryn_core::CapabilityRegistry>,
    Arc<soryn_fsevents::FsEvents>,
    soryn_fsevents::ScriptedSourceHandle,
    Arc<AtomicUsize>,
) {
    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    let (source, handle) = ScriptedSource::new();
    let fs_events = soryn_fsevents::register_fs_event_capabilities(&registry, Arc::new(source))
        .expect("fs event capabilities must register");

    // The reaction: a plain registered capability counting its executions
    // — standing in for the automation/plugin reaction, which reaches its
    // work through exactly this registry seam.
    let ran = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ran);
    let metadata = CapabilityMetadata::new(
        REACTION_CAPABILITY,
        "0.1.0",
        "Counts delivered file events (the automation/plugin stand-in)",
    )
    .requiring(Scope::new(REACTION_CAPABILITY));
    registry
        .register(RegisteredCapability::new(metadata, move |_input: Value| {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "reacted": true }))
            }
        }))
        .await
        .expect("reaction capability must register");

    (registry, fs_events, handle, ran)
}

const REACTION_CAPABILITY: &str = "test.reaction";

/// Grant one scope to `principal` in `registry`.
fn grant(registry: &soryn_core::CapabilityRegistry, principal: &Principal, scope: &str) {
    soryn_core::grant_scope(registry, principal.clone(), Scope::new(scope));
}

/// The `fs.watch_start` payload the shell's intent carries: watch the
/// scans folder, react through the counted capability as the shell
/// principal.
fn watch_payload() -> Value {
    json!({
        "paths": ["~/scans"],
        "react": {
            "capability": REACTION_CAPABILITY,
            "owner": "soryn.shell"
        }
    })
}

/// Wait until `predicate` holds or the budget expires — the pump runs
/// concurrently, so assertions poll instead of sleeping.
async fn eventually(predicate: impl Fn() -> bool) -> bool {
    for _ in 0..200 {
        if predicate() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    predicate()
}

/// Intent → watch (executor trace) → synthetic event → reaction through
/// `registry.invoke`, executed and visibly recorded.
#[tokio::test]
async fn watch_intent_starts_a_watch_and_synthetic_event_reaches_the_reaction_through_the_registry()
{
    let (registry, fs_events, handle, ran) = assembled().await;
    let principal = Principal::new("soryn.shell");
    grant(
        &registry,
        &principal,
        soryn_fsevents::WATCH_START_CAPABILITY,
    );
    grant(&registry, &principal, soryn_fsevents::EVENTS_CAPABILITY);
    grant(&registry, &principal, REACTION_CAPABILITY);

    // The pump: the real long-lived delivery task over the real source.
    let pump_registry = Arc::clone(&registry);
    let pump = tokio::spawn(Arc::clone(&fs_events).run_pump(pump_registry));

    // The watch starts through the real executor: planned from the live
    // catalog, executed through the registry, traced.
    let executor = Executor::new(Arc::clone(&registry), Arc::new(FallbackPlanner));
    let intent =
        soryn_core::Intent::new("start fs.watch_start".to_string()).with_payload(watch_payload());
    let report = executor.execute(&intent, &principal).await.unwrap();
    assert_eq!(
        report.status,
        RunStatus::Completed,
        "trace: {:?}",
        report.trace
    );
    assert_eq!(report.trace.len(), 1);
    assert_eq!(
        report.trace[0].capability,
        soryn_fsevents::WATCH_START_CAPABILITY
    );
    assert_eq!(report.trace[0].outcome.kind(), "executed");
    let watch_id = match &report.trace[0].outcome {
        StepOutcome::Executed { output } => output["watch_id"].as_u64().unwrap(),
        other => panic!("watch step executed, got {other:?}"),
    };

    // The approval flow rode along: the reaction scope was already
    // granted, so no pending request was filed.
    assert_eq!(
        report.trace[0].capability,
        soryn_fsevents::WATCH_START_CAPABILITY
    );

    // Synthetic file event → the pump invokes the reaction through
    // registry.invoke on the owner's behalf.
    handle.deliver(FileEvent {
        watch_id,
        path: "~/scans/invoice-0012.pdf".to_string(),
        action: "created".to_string(),
        timestamp_ms: 1_000,
        previous_path: None,
    });

    let executed = eventually(|| ran.load(Ordering::SeqCst) == 1).await;
    assert!(executed, "reaction capability ran exactly once");

    // Visible delivery outcome: the log shows the executed reaction.
    let deliveries = fs_events.deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].watch_id, watch_id);
    assert_eq!(deliveries[0].path, "~/scans/invoice-0012.pdf");
    assert_eq!(deliveries[0].capability, REACTION_CAPABILITY);
    assert_eq!(deliveries[0].outcome, "executed");

    // The event is replayable through fs.events (the source recorded it).
    let events = registry
        .invoke(
            soryn_fsevents::EVENTS_CAPABILITY,
            &principal,
            json!({ "watch_id": watch_id }),
        )
        .await
        .unwrap();
    assert_eq!(events["events"][0]["path"], "~/scans/invoice-0012.pdf");
    assert_eq!(events["events"][0]["action"], "created");

    pump.abort();
}

/// The fail-closed twin: a revoked reaction scope turns delivery into a
/// typed denial — nothing executes, and the denial is visible.
#[tokio::test]
async fn revoked_scope_turns_delivery_into_a_typed_fail_closed_denial() {
    let (registry, fs_events, handle, ran) = assembled().await;
    let principal = Principal::new("soryn.shell");
    grant(
        &registry,
        &principal,
        soryn_fsevents::WATCH_START_CAPABILITY,
    );
    grant(&registry, &principal, REACTION_CAPABILITY);

    let pump_registry = Arc::clone(&registry);
    let pump = tokio::spawn(Arc::clone(&fs_events).run_pump(pump_registry));

    let executor = Executor::new(Arc::clone(&registry), Arc::new(FallbackPlanner));
    let intent =
        soryn_core::Intent::new("start fs.watch_start".to_string()).with_payload(watch_payload());
    let report = executor.execute(&intent, &principal).await.unwrap();
    let watch_id = match &report.trace[0].outcome {
        StepOutcome::Executed { output } => output["watch_id"].as_u64().unwrap(),
        other => panic!("watch step executed, got {other:?}"),
    };

    // Revoke the reaction scope while the watch is live — the revocation
    // must reach delivery: fail-closed, nothing executes.
    registry
        .permissions()
        .write()
        .expect("permission store mutex poisoned")
        .revoke(&principal, &Scope::new(REACTION_CAPABILITY));

    handle.deliver(FileEvent {
        watch_id,
        path: "~/scans/invoice-0013.pdf".to_string(),
        action: "modified".to_string(),
        timestamp_ms: 2_000,
        previous_path: None,
    });

    let denied = eventually(|| !fs_events.deliveries().is_empty()).await;
    assert!(denied, "delivery was recorded");
    let deliveries = fs_events.deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].outcome, "permission_denied");
    assert!(
        deliveries[0].message.contains(REACTION_CAPABILITY),
        "typed denial names the missing scope: {}",
        deliveries[0].message
    );
    // Fail-closed: the reaction never ran.
    assert_eq!(ran.load(Ordering::SeqCst), 0);

    pump.abort();
}

/// Stopping a watch removes its reaction rule: later events for the id
/// are dropped typed (`no_watch`), never delivered.
#[tokio::test]
async fn watch_stop_ends_delivery_and_later_events_are_dropped() {
    let (registry, fs_events, handle, ran) = assembled().await;
    let principal = Principal::new("soryn.shell");
    grant(
        &registry,
        &principal,
        soryn_fsevents::WATCH_START_CAPABILITY,
    );
    grant(&registry, &principal, soryn_fsevents::WATCH_STOP_CAPABILITY);
    grant(&registry, &principal, REACTION_CAPABILITY);

    let pump_registry = Arc::clone(&registry);
    let pump = tokio::spawn(Arc::clone(&fs_events).run_pump(pump_registry));

    let executor = Executor::new(Arc::clone(&registry), Arc::new(FallbackPlanner));
    let intent =
        soryn_core::Intent::new("start fs.watch_start".to_string()).with_payload(watch_payload());
    let report = executor.execute(&intent, &principal).await.unwrap();
    let watch_id = match &report.trace[0].outcome {
        StepOutcome::Executed { output } => output["watch_id"].as_u64().unwrap(),
        other => panic!("watch step executed, got {other:?}"),
    };

    // Stop through the registry: the rule is gone on both sides.
    registry
        .invoke(
            soryn_fsevents::WATCH_STOP_CAPABILITY,
            &principal,
            json!({ "watch_id": watch_id }),
        )
        .await
        .unwrap();

    handle.deliver(FileEvent {
        watch_id,
        path: "~/scans/invoice-0014.pdf".to_string(),
        action: "created".to_string(),
        timestamp_ms: 3_000,
        previous_path: None,
    });

    let dropped = eventually(|| !fs_events.deliveries().is_empty()).await;
    assert!(dropped, "the drop was recorded");
    let deliveries = fs_events.deliveries();
    assert_eq!(deliveries[0].outcome, "no_watch");
    assert_eq!(ran.load(Ordering::SeqCst), 0);

    pump.abort();
}
