//! Host-API registration: builds the `app` facade into the raw engine.
//!
//! This is the *only* registration path a plugin script sees. The raw
//! engine ships with nothing; every capability the script can touch is
//! a method on the `app` constant installed here, and every method
//! re-checks the manifest grant before it touches the bridge — denial
//! at the operation, not just at load.

use std::sync::{Arc, Mutex};

use rhai::{Dynamic, Engine, EvalAltResult, Position, Scope};
use serde_json::json;

use crate::error::{bridge_error_to_rhai_string, PluginBridgeError, SuspensionReason};
use crate::facade::{
    AppV1, EventsApi, FileContent, FileInfo, FsApi, Subscription, SystemApi, TimersApi, V1Api,
};
use crate::manifest::path_is_under_grant;
use crate::runtime::{InvocationRecord, PluginBridge, RunState};

/// The scope the facade checks for each capability namespace.
fn scope_for(capability: &str) -> String {
    format!("plugin.{capability}")
}

/// Throw a typed denial into the script: the message carries
/// `plugin.denied: <capability>` so scripts can match it, and the
/// structured kind stays recoverable on the Rust side.
fn denial(capability: &str) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        Dynamic::from(bridge_error_to_rhai_string(&PluginBridgeError::Denied {
            capability: capability.to_string(),
        })),
        Position::NONE,
    ))
}

/// Throw a bridge failure (failed / unknown action) into the script.
fn bridge_failure(err: &PluginBridgeError) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        Dynamic::from(bridge_error_to_rhai_string(err)),
        Position::NONE,
    ))
}

/// Record one invocation outcome in the run's log.
fn record(state: &RunState, capability: &str, action: &str, outcome: &str) {
    state.record(InvocationRecord {
        capability: capability.to_string(),
        action: action.to_string(),
        outcome: outcome.to_string(),
    });
}

/// The shared pre-flight every facade operation runs before the bridge:
/// deadline, queue, host-call budget, manifest declaration, and the
/// approved-scope check. Denial here means the operation never runs and
/// never reaches the host capability.
fn preflight(
    state: &mut RunState,
    bridge: &dyn PluginBridge,
    capability: &str,
    action: &str,
    declared: bool,
) -> Result<(), Box<EvalAltResult>> {
    state.begin_host_call()?;
    if !declared {
        record(state, capability, action, "denied");
        return Err(denial(capability));
    }
    let scope = scope_for(capability);
    if !bridge.granted(&state.plugin).contains(&scope) {
        record(state, capability, action, "denied");
        return Err(denial(capability));
    }
    Ok(())
}

/// Install the `app` facade: register the facade types and their
/// methods, and prepare the `app` scope constant.
///
/// Each method closure gets its own clone of the bridge and the run
/// state — Rhai's `register_fn` closures are `move` and live as long
/// as the engine.
pub(crate) fn register_facade(
    engine: &mut Engine,
    bridge: Arc<dyn PluginBridge>,
    state: Arc<Mutex<RunState>>,
) {
    // Facade types: registered with names but no constructors, so a
    // script can hold and pass values it was given but cannot forge or
    // construct new ones.
    engine.build_type::<AppV1>();
    engine.build_type::<V1Api>();
    engine.build_type::<FsApi>();
    engine.build_type::<EventsApi>();
    engine.build_type::<TimersApi>();
    engine.build_type::<SystemApi>();
    engine.build_type::<FileInfo>();
    engine.build_type::<FileContent>();
    engine.build_type::<Subscription>();

    // --- app: the facade root ---------------------------------------
    engine.register_fn("version", |_app: &mut AppV1| AppV1::version());

    // app.v1 — the versioned namespace. A v2 facade registers a `v2`
    // getter; v1 objects never change shape.
    engine.register_get("v1", |_app: &mut AppV1| V1Api);

    // --- app.v1.fs ----------------------------------------------------
    engine.register_get("fs", |_v1: &mut V1Api| FsApi);

    let bridge_fs_read = Arc::clone(&bridge);
    let state_fs_read = Arc::clone(&state);
    engine.register_fn(
        "read",
        move |_fs: &mut FsApi, path: &str| -> Result<FileContent, Box<EvalAltResult>> {
            let mut state = lock(&state_fs_read);
            let declared = state
                .caps
                .fs_read
                .iter()
                .any(|grant| path_is_under_grant(path, grant));
            preflight(&mut state, bridge_fs_read.as_ref(), "fs", "read", declared)?;
            match bridge_fs_read.invoke(&state.plugin, "fs", "read", json!({ "path": path })) {
                Ok(out) => {
                    record(&state, "fs", "read", "ok");
                    Ok(FileContent {
                        path: path.into(),
                        text: out
                            .get("text")
                            .and_then(|t| t.as_str())
                            .unwrap_or_default()
                            .into(),
                    })
                }
                Err(err) => {
                    record(&state, "fs", "read", err.kind());
                    Err(bridge_failure(&err))
                }
            }
        },
    );

    let bridge_fs_info = Arc::clone(&bridge);
    let state_fs_info = Arc::clone(&state);
    engine.register_fn(
        "info",
        move |_fs: &mut FsApi, path: &str| -> Result<FileInfo, Box<EvalAltResult>> {
            let mut state = lock(&state_fs_info);
            let declared = state
                .caps
                .fs_read
                .iter()
                .any(|grant| path_is_under_grant(path, grant));
            preflight(&mut state, bridge_fs_info.as_ref(), "fs", "info", declared)?;
            match bridge_fs_info.invoke(&state.plugin, "fs", "info", json!({ "path": path })) {
                Ok(out) => {
                    record(&state, "fs", "info", "ok");
                    Ok(FileInfo {
                        path: path.into(),
                        size: out.get("size").and_then(|s| s.as_i64()).unwrap_or(0),
                        readable: out
                            .get("readable")
                            .and_then(|r| r.as_bool())
                            .unwrap_or(false),
                    })
                }
                Err(err) => {
                    record(&state, "fs", "info", err.kind());
                    Err(bridge_failure(&err))
                }
            }
        },
    );

    // --- app.v1.events --------------------------------------------------
    engine.register_get("events", |_v1: &mut V1Api| EventsApi);

    let bridge_events_sub = Arc::clone(&bridge);
    let state_events_sub = Arc::clone(&state);
    engine.register_fn(
        "subscribe",
        move |_ev: &mut EventsApi, event: &str| -> Result<Subscription, Box<EvalAltResult>> {
            let mut state = lock(&state_events_sub);
            let declared = state.caps.events.iter().any(|e| e == event);
            preflight(
                &mut state,
                bridge_events_sub.as_ref(),
                "events",
                "subscribe",
                declared,
            )?;
            if state.subscriptions >= state.max_subscriptions {
                record(&state, "events", "subscribe", "suspended");
                return Err(crate::runtime::suspension_error(
                    SuspensionReason::SubscriptionBudget,
                ));
            }
            match bridge_events_sub.invoke(
                &state.plugin,
                "events",
                "subscribe",
                json!({ "event": event }),
            ) {
                Ok(out) => {
                    state.subscriptions += 1;
                    record(&state, "events", "subscribe", "ok");
                    Ok(Subscription {
                        id: out
                            .get("id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .into(),
                        subject: event.into(),
                    })
                }
                Err(err) => {
                    record(&state, "events", "subscribe", err.kind());
                    Err(bridge_failure(&err))
                }
            }
        },
    );

    let bridge_events_unsub = Arc::clone(&bridge);
    let state_events_unsub = Arc::clone(&state);
    engine.register_fn(
        "unsubscribe",
        move |_ev: &mut EventsApi, id: &str| -> Result<(), Box<EvalAltResult>> {
            let mut state = lock(&state_events_unsub);
            preflight(
                &mut state,
                bridge_events_unsub.as_ref(),
                "events",
                "unsubscribe",
                true,
            )?;
            match bridge_events_unsub.invoke(
                &state.plugin,
                "events",
                "unsubscribe",
                json!({ "id": id }),
            ) {
                Ok(_) => {
                    state.subscriptions = state.subscriptions.saturating_sub(1);
                    record(&state, "events", "unsubscribe", "ok");
                    Ok(())
                }
                Err(err) => {
                    record(&state, "events", "unsubscribe", err.kind());
                    Err(bridge_failure(&err))
                }
            }
        },
    );

    // --- app.v1.timers --------------------------------------------------
    engine.register_get("timers", |_v1: &mut V1Api| TimersApi);

    let bridge_timers_schedule = Arc::clone(&bridge);
    let state_timers_schedule = Arc::clone(&state);
    engine.register_fn(
        "schedule",
        move |_tm: &mut TimersApi,
              description: &str,
              every_ms: i64|
              -> Result<Subscription, Box<EvalAltResult>> {
            let mut state = lock(&state_timers_schedule);
            let timers_declared = state.caps.timers;
            preflight(
                &mut state,
                bridge_timers_schedule.as_ref(),
                "timers",
                "schedule",
                timers_declared,
            )?;
            if state.timers >= state.max_timers {
                record(&state, "timers", "schedule", "suspended");
                return Err(crate::runtime::suspension_error(
                    SuspensionReason::TimerBudget,
                ));
            }
            match bridge_timers_schedule.invoke(
                &state.plugin,
                "timers",
                "schedule",
                json!({ "description": description, "every_ms": every_ms }),
            ) {
                Ok(out) => {
                    state.timers += 1;
                    record(&state, "timers", "schedule", "ok");
                    Ok(Subscription {
                        id: out
                            .get("id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .into(),
                        subject: description.into(),
                    })
                }
                Err(err) => {
                    record(&state, "timers", "schedule", err.kind());
                    Err(bridge_failure(&err))
                }
            }
        },
    );

    let bridge_timers_cancel = Arc::clone(&bridge);
    let state_timers_cancel = Arc::clone(&state);
    engine.register_fn(
        "cancel",
        move |_tm: &mut TimersApi, id: &str| -> Result<(), Box<EvalAltResult>> {
            let mut state = lock(&state_timers_cancel);
            let timers_declared = state.caps.timers;
            preflight(
                &mut state,
                bridge_timers_cancel.as_ref(),
                "timers",
                "cancel",
                timers_declared,
            )?;
            match bridge_timers_cancel.invoke(
                &state.plugin,
                "timers",
                "cancel",
                json!({ "id": id }),
            ) {
                Ok(_) => {
                    state.timers = state.timers.saturating_sub(1);
                    record(&state, "timers", "cancel", "ok");
                    Ok(())
                }
                Err(err) => {
                    record(&state, "timers", "cancel", err.kind());
                    Err(bridge_failure(&err))
                }
            }
        },
    );

    // --- app.v1.system --------------------------------------------------
    engine.register_get("system", |_v1: &mut V1Api| SystemApi);

    engine.register_fn("version", |_sys: &mut SystemApi| AppV1::version());
}

/// Push the `app` facade root into the run scope as a constant: scripts
/// see it but cannot reassign it, and no internal type sits in globals.
pub(crate) fn push_app_constant(scope: &mut Scope) {
    scope.push_constant("app", Dynamic::from(AppV1));
}

/// Lock the run state, recovering from poisoning — the counters are
/// quota diagnostics; a panicked script must not wedge the host.
fn lock(state: &Arc<Mutex<RunState>>) -> std::sync::MutexGuard<'_, RunState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
