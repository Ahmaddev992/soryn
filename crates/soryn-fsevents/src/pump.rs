//! The event pump: a long-lived task consuming the source's event stream
//! and calling `registry.invoke` per delivery — automations and plugins
//! react scope-checked and traced, exactly like a shell intent (spec D1,
//! the "automatic use" rule). The executor needs zero changes: delivery
//! is an ordinary gated invocation, and every outcome lands in the
//! delivery log the shell can show.

use std::sync::Arc;

use serde_json::Value;
use soryn_core::{CapabilityRegistry, CoreError};

use crate::capability::{DeliveryLog, DeliveryRecord, WatchTable};
use crate::error::FsError;
use crate::event::FileEvent;
use crate::source::FileEventSource;

/// Consume the source's event stream until it closes: for each event,
/// resolve the watch rule, check the path against the rule's granted
/// paths, and invoke the reaction capability on the owner's behalf.
/// Fail-closed: a revoked scope, an unknown watch, or an off-rule path
/// becomes a recorded typed outcome — never a panic, never an unguarded
/// execution.
pub(crate) async fn run(
    source: Arc<dyn FileEventSource>,
    watch_table: Arc<WatchTable>,
    deliveries: Arc<DeliveryLog>,
    registry: Arc<CapabilityRegistry>,
) -> Result<(), FsError> {
    let mut stream = source.take_event_stream().await?;
    while let Some(event) = stream.recv().await {
        let record = deliver(&event, &watch_table, &registry).await;
        deliveries.record(record);
    }
    // The stream closed: the source is gone (broker stopped, test channel
    // dropped). The pump ends — restart/supervision is the host's job
    // (D4 owns it for the broker path).
    Ok(())
}

/// One delivery, typed and recorded. Factored out of the loop so the
/// decision is unit-testable.
async fn deliver(
    event: &FileEvent,
    watch_table: &WatchTable,
    registry: &CapabilityRegistry,
) -> DeliveryRecord {
    let base = DeliveryRecord {
        watch_id: event.watch_id,
        path: event.path.clone(),
        action: event.action.clone(),
        capability: String::new(),
        outcome: String::new(),
        message: String::new(),
    };

    let Some(rule) = watch_table.get(event.watch_id) else {
        return DeliveryRecord {
            capability: String::new(),
            outcome: "no_watch".to_owned(),
            message: format!("no watch registered with id {}", event.watch_id),
            ..base
        };
    };

    // Defense in depth: an event outside the watch's granted paths is
    // dropped fail-closed, whoever claims to have sent it.
    if !rule.covers(&event.path) {
        return DeliveryRecord {
            capability: rule.react.capability.clone(),
            outcome: "path_not_granted".to_owned(),
            message: format!(
                "path '{}' is outside watch {} paths {:?}",
                event.path, event.watch_id, rule.paths
            ),
            ..base
        };
    }

    // The reaction is an ordinary gated invocation — scope check first,
    // typed denial when the owner's scope was revoked; nothing executes.
    let principal = soryn_core::Principal::new(rule.react.owner.clone());
    let input = reaction_input(&rule.react.input, event);
    match registry
        .invoke(&rule.react.capability, &principal, input)
        .await
    {
        Ok(_) => DeliveryRecord {
            capability: rule.react.capability.clone(),
            outcome: "executed".to_owned(),
            message: String::new(),
            ..base
        },
        Err(CoreError::PermissionDenied { scope, .. }) => DeliveryRecord {
            capability: rule.react.capability.clone(),
            outcome: "permission_denied".to_owned(),
            message: format!("missing scope '{scope}'"),
            ..base
        },
        Err(CoreError::CapabilityFailed { message, .. }) => DeliveryRecord {
            capability: rule.react.capability.clone(),
            outcome: "failed".to_owned(),
            message,
            ..base
        },
        Err(other) => DeliveryRecord {
            capability: rule.react.capability.clone(),
            outcome: "failed".to_owned(),
            message: other.to_string(),
            ..base
        },
    }
}

/// The reaction's input: the event under `input["event"]`, merged over the
/// watch's static reaction input (watch_rule.react.input fields win only
/// where explicitly set; the event never collides on the "event" key).
fn reaction_input(react_input: &Value, event: &FileEvent) -> Value {
    let mut input = match react_input {
        Value::Object(map) => Value::Object(map.clone()),
        Value::Null => serde_json::json!({}),
        other => other.clone(),
    };
    if let Value::Object(ref mut map) = input {
        map.insert(
            "event".to_owned(),
            serde_json::json!({
                "watch_id": event.watch_id,
                "path": event.path,
                "action": event.action,
                "timestamp_ms": event.timestamp_ms,
            }),
        );
    }
    input
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::{ReactRule, WatchRule};

    fn rule(paths: &[&str]) -> WatchRule {
        WatchRule {
            watch_id: 1,
            paths: paths.iter().map(|p| p.to_string()).collect(),
            react: ReactRule {
                capability: "test.reaction".to_owned(),
                owner: "test.shell".to_owned(),
                input: Value::Null,
            },
        }
    }

    fn event(watch_id: u64, path: &str) -> FileEvent {
        FileEvent {
            watch_id,
            path: path.to_owned(),
            action: "modified".to_owned(),
            timestamp_ms: 7,
            previous_path: None,
        }
    }

    #[tokio::test]
    async fn event_without_a_watch_is_dropped_typed() {
        let table = WatchTable::new();
        let registry = Arc::new(CapabilityRegistry::new());
        let record = deliver(&event(9, "/a/f.txt"), &table, &registry).await;
        assert_eq!(record.outcome, "no_watch");
    }

    #[tokio::test]
    async fn event_outside_the_rule_paths_is_dropped_fail_closed() {
        let table = WatchTable::new();
        table.insert(rule(&["/a"]));
        let registry = Arc::new(CapabilityRegistry::new());
        let record = deliver(&event(1, "/b/f.txt"), &table, &registry).await;
        assert_eq!(record.outcome, "path_not_granted");
    }

    #[tokio::test]
    async fn revoked_scope_delivers_a_typed_denial_and_nothing_executes() {
        let table = WatchTable::new();
        table.insert(rule(&["/a"]));
        let registry = Arc::new(CapabilityRegistry::new());
        let metadata =
            soryn_core::CapabilityMetadata::new("test.reaction", "0.1.0", "counts deliveries")
                .requiring(soryn_core::Scope::new("test.reaction"));
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&ran);
        registry
            .register(soryn_core::RegisteredCapability::new(
                metadata,
                move |_input: Value| {
                    let counter = Arc::clone(&counter);
                    async move {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(serde_json::json!({"reacted": true}))
                    }
                },
            ))
            .await
            .unwrap();

        let owner = soryn_core::Principal::new("test.shell");
        soryn_core::grant_scope(
            &registry,
            owner.clone(),
            soryn_core::Scope::new("test.reaction"),
        );

        // Granted: the reaction executes.
        let record = deliver(&event(1, "/a/f.txt"), &table, &registry).await;
        assert_eq!(record.outcome, "executed");
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Revoked: typed denial, fail-closed — the reaction did not run.
        registry
            .permissions()
            .write()
            .expect("permission store mutex poisoned")
            .revoke(&owner, &soryn_core::Scope::new("test.reaction"));
        let record = deliver(&event(1, "/a/f.txt"), &table, &registry).await;
        assert_eq!(record.outcome, "permission_denied");
        assert!(record.message.contains("test.reaction"));
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn reaction_input_carries_the_event_under_the_event_key() {
        let input = reaction_input(&serde_json::json!({"tag": "scans"}), &event(1, "/a/f.txt"));
        assert_eq!(input["tag"], "scans");
        assert_eq!(input["event"]["path"], "/a/f.txt");
        assert_eq!(input["event"]["watch_id"], 1);

        // Null reaction input still yields the event.
        let input = reaction_input(&Value::Null, &event(2, "/b/g.txt"));
        assert_eq!(input["event"]["path"], "/b/g.txt");
    }
}
