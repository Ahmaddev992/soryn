//! Runtime hooks (D3.1): fire an automation through the existing LuaJIT
//! sandbox and record the outcome in the audit trail.
//!
//! The runner is deliberately thin — it is the connective tissue between
//! the model and the runtime, not a new execution engine. Trigger
//! dispatch: an event runs an automation only when it matches the
//! automation's declared [`Trigger`]; everything else is a typed
//! refusal before any script code loads. Execution: the existing
//! [`ScriptRuntime`] (sandboxed globals, capability bridge, deadline
//! hook) does the running. Recording: every finished run — success,
//! failure, or denial — lands in the [`AuditTrail`] with the run's
//! capability invocation trace.

use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use serde_json::Value as Json;

use crate::audit::{AuditRecord, AuditTrail};
use crate::model::{Automation, Trigger, TriggerEvent};
use crate::{InvocationRecord, ScriptRuntime, TimeoutConfig};

/// Why the runner refused to fire an automation. Refusals happen before
/// any script code loads — the sandbox is never reached.
#[derive(Debug, thiserror::Error)]
#[error("automation {automation:?} declares a {declared} trigger but was fired by a {fired} event")]
pub struct TriggerMismatch {
    /// The automation that was fired off-trigger.
    pub automation: String,
    /// The trigger kind the automation declares.
    pub declared: String,
    /// The trigger kind of the incoming event.
    pub fired: String,
}

impl TriggerMismatch {
    /// Stable machine-readable kind, for status lines and tests.
    pub fn kind(&self) -> &'static str {
        "trigger-mismatch"
    }
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunStatus {
    /// The script ran to completion and produced a result.
    Completed {
        /// The script's return value as JSON.
        result: Json,
    },
    /// The script failed (compile error, Lua error, timeout) or the
    /// bridge denied a call the script let surface.
    Failed {
        /// The `AutomationError::kind` of the underlying failure.
        kind: String,
        /// The failure message.
        message: String,
    },
}

/// The outcome of one automation run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunOutcome {
    /// The automation that ran.
    pub automation: String,
    /// The trigger kind that fired it.
    pub trigger: String,
    /// How the run ended.
    pub status: RunStatus,
    /// Capability invocations the run made, in order — the same trace
    /// the plan/execute/result strip shows for shell intents.
    pub invocations: Vec<InvocationRecord>,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

impl RunOutcome {
    /// The audit status line: `"ok"` or the failure kind.
    pub fn audit_status(&self) -> &str {
        match &self.status {
            RunStatus::Completed { .. } => "ok",
            RunStatus::Failed { kind, .. } => kind,
        }
    }

    /// The failure message, when the run failed.
    pub fn error_message(&self) -> Option<String> {
        match &self.status {
            RunStatus::Completed { .. } => None,
            RunStatus::Failed { message, .. } => Some(message.clone()),
        }
    }
}

/// Fire `automation` for `event`, if the event matches its declared
/// trigger.
///
/// The lifecycle this owns: validate the trigger match → run the script
/// through the existing LuaJIT sandbox with the host's bridge → record
/// the outcome (success or failure) in `trail`. A
/// [`TriggerMismatch`] refuses before anything runs and records
/// nothing — the automation was never legitimately fired.
pub fn run(
    automation: &Automation,
    event: &TriggerEvent,
    bridge: Arc<dyn crate::CapabilityBridge>,
    config: TimeoutConfig,
    trail: &dyn AuditTrail,
) -> Result<RunOutcome, TriggerMismatch> {
    ensure_trigger_matches(automation, event)?;

    let started = Instant::now();
    let runtime = ScriptRuntime::new(&automation.name, Arc::clone(&bridge), config);
    let (status, invocations) = match runtime {
        Ok(runtime) => {
            // The runtime owns the invocation log; read it while it is
            // still alive, then let it drop.
            let result = runtime.run(&automation.script);
            let invocations = runtime.invocations();
            match result {
                Ok(result) => (RunStatus::Completed { result }, invocations),
                Err(err) => (
                    RunStatus::Failed {
                        kind: err.kind().to_string(),
                        message: err.to_string(),
                    },
                    invocations,
                ),
            }
        }
        Err(err) => (
            RunStatus::Failed {
                kind: err.kind().to_string(),
                message: err.to_string(),
            },
            Vec::new(),
        ),
    };

    let outcome = RunOutcome {
        automation: automation.name.clone(),
        trigger: event.kind().to_string(),
        status,
        invocations,
        duration_ms: started.elapsed().as_millis() as u64,
    };

    // Every run — success, failure, denial — appears in the trail.
    trail.record(AuditRecord::now(
        &outcome.automation,
        &outcome.trigger,
        outcome.audit_status(),
        outcome.error_message(),
        outcome.invocations.clone(),
        outcome.duration_ms,
    ));
    Ok(outcome)
}

/// Does `event` legitimately fire `automation`? The kind must match, and
/// the payload must agree with the declared trigger: the fired schedule
/// is the declared one, the file event is a declared kind under the
/// declared path, the capability event names the declared subscription.
fn ensure_trigger_matches(
    automation: &Automation,
    event: &TriggerEvent,
) -> Result<(), TriggerMismatch> {
    let payload_agrees = match (&automation.trigger, event) {
        (Trigger::Manual, TriggerEvent::Manual) => true,
        (
            Trigger::Schedule {
                schedule: declared_schedule,
            },
            TriggerEvent::Schedule { schedule },
        ) => declared_schedule == schedule,
        (
            Trigger::FileEvent {
                path: declared_path,
                events,
            },
            TriggerEvent::FileEvent { path, kind },
        ) => events.contains(kind) && path_under(path, declared_path),
        (
            Trigger::CapabilityEvent {
                capability: declared_capability,
                action: declared_action,
            },
            TriggerEvent::CapabilityEvent { capability, action },
        ) => declared_capability == capability && declared_action == action,
        // Same kind tag but different variant shapes (future triggers).
        _ => false,
    };
    if automation.trigger.kind() == event.kind() && payload_agrees {
        Ok(())
    } else {
        Err(TriggerMismatch {
            automation: automation.name.clone(),
            declared: automation.trigger.kind().to_string(),
            fired: event.kind().to_string(),
        })
    }
}

/// Is `candidate` the declared path itself or under it? Component-boundary
/// aware: `/downloads` does not match `/downloads-old`.
fn path_under(candidate: &str, declared: &str) -> bool {
    let declared = declared.trim_end_matches('/');
    candidate == declared
        || candidate
            .strip_prefix(declared)
            .is_some_and(|rest| rest.starts_with('/'))
}
