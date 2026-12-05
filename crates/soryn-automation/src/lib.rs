//! SORYN automation — trusted user automation host.
//!
//! Stage 0: a LuaJIT scripting runtime with an explicitly granted
//! capability bridge, a per-script execution timeout, and hot-reload.
//!
//! # Trust model (spec: art_F65AXbqf, "Scripting & Plugins")
//!
//! A script is *cooperative* code: it can do only what the host grants,
//! through the injected [`CapabilityBridge`] — nothing else. The bare
//! environment deliberately exposes no `io`, `os`, `debug`, `package`,
//! `require`, `loadfile`, or `dofile` libraries, so a script cannot read
//! files, spawn processes, or load foreign code by itself. Because the
//! bridge is a Rust trait, `soryn-automation` stays decoupled from
//! `soryn-core`'s registry and permission gate; the orchestrator injects
//! its own implementation.
//!
//! Process isolation for *untrusted* code (marketplace plugins) is a
//! stage-2 concern (Rhai host + helper process); this crate hosts
//! *trusted* user automations under policy enforcement.

mod audit;
mod file_event;
mod hotreload;
mod model;
mod runner;
mod runtime;
mod schedule;
mod scheduler;
mod store;

pub use audit::{AuditLog, AuditRecord, AuditTrail, MemoryAuditTrail, TeeAuditTrail};
pub use file_event::{action_to_event_kind, route, EventSkip, WatchEvent};
pub use hotreload::{
    checksums_for_dir, read_script_source, reload_plan, script_checksum, sync_scripts_dir,
    ReloadAction, ScriptChecksum, ScriptChecksums, SyncError,
};
pub use model::{
    validate_manifest, Automation, AutomationManifest, FileEventKind, LoadError, Trigger,
    TriggerEvent, MANIFEST_FORMAT_VERSION,
};
pub use runner::{run, RunOutcome, RunStatus, TriggerMismatch};
pub use runtime::{ScriptRuntime, TimeoutConfig};
pub use schedule::{parse as parse_schedule, Schedule, ScheduleError};
pub use scheduler::{
    record_missed, Clock, FixedClock, MissedRun, ScheduleState, Scheduler, SchedulerError,
    TickOutcome, WallClock,
};
pub use store::AutomationStore;

use std::fmt;

use serde::{Deserialize, Serialize};

use serde_json::Value as Json;

/// A granted automation capability, as the host's registry defines it.
///
/// Grants are explicit and per-script; the host API exposes nothing a
/// script has not been granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// Watch rules over granted paths.
    Files,
    /// Event subscriptions.
    Events,
    /// Timers and schedules.
    Timers,
    /// Shell/UI commands from the bounded queue.
    Ui,
    /// Local inference (planner, extract, summarize).
    Ai,
    /// Scene presets (stage 5): apply a validated preset through the
    /// `scene.preset.apply` registry capability. The look data is
    /// validated by the shared preset loader before it reaches the
    /// renderer; motion policy stays OS-driven below the capability.
    Scene,
}

impl Capability {
    /// Every capability, in stable display order — the editor's
    /// permission checklist and any surface that offers the full
    /// grant vocabulary render from this, never a hand-copied list.
    pub const ALL: [Capability; 6] = [
        Capability::Files,
        Capability::Events,
        Capability::Timers,
        Capability::Ui,
        Capability::Ai,
        Capability::Scene,
    ];

    /// Stable wire name, used on the Lua side as the namespace table key
    /// (`automation.files`, `automation.ai`, ...).
    pub fn as_str(&self) -> &'static str {
        match self {
            Capability::Files => "files",
            Capability::Events => "events",
            Capability::Timers => "timers",
            Capability::Ui => "ui",
            Capability::Ai => "ai",
            Capability::Scene => "scene",
        }
    }

    /// Parse the wire name; unknown names come from foreign configs.
    pub fn parse(name: &str) -> Option<Capability> {
        match name {
            "files" => Some(Capability::Files),
            "events" => Some(Capability::Events),
            "timers" => Some(Capability::Timers),
            "ui" => Some(Capability::Ui),
            "ai" => Some(Capability::Ai),
            "scene" => Some(Capability::Scene),
            _ => None,
        }
    }

    /// The permission-prompt scope name this capability declares
    /// (D6.3): `automation.<capability>` — the string the run gate
    /// compares against the remembered grant record and the prompt
    /// shows the user. `parse` does not accept it back: the manifest
    /// speaks the bare wire names; this is the scope vocabulary.
    pub fn scope_name(&self) -> String {
        format!("automation.{}", self.as_str())
    }
}

/// How a capability invocation reaches the host's registry and permission
/// gate.
///
/// The automation host never answers "may I?" itself — it forwards every
/// call to this bridge, which the orchestrator (soryn-core) implements so
/// the registry, permission model, and plan/execute/result strip stay the
/// single source of truth.
pub trait CapabilityBridge: Send + Sync + 'static {
    /// Capabilities the host has approved for the named script.
    fn granted(&self, script: &str) -> Vec<Capability>;

    /// Run a host capability. Returns `Err` with a host-side reason when
    /// the registry denies, fails, or does not know the capability.
    fn invoke(
        &self,
        script: &str,
        capability: Capability,
        action: &str,
        args: Json,
    ) -> Result<Json, BridgeError>;
}

/// Why a bridge rejected an invocation.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    /// The permission gate denied this capability for the script.
    #[error("capability not granted: {}", .0.as_str())]
    Denied(Capability),
    /// The capability was granted but the host call failed.
    #[error("capability {} action {action:?} failed: {message}", .capability.as_str())]
    Failed {
        capability: Capability,
        action: String,
        message: String,
    },
    /// The action is not part of the capability's host API.
    #[error("unknown action {action:?} on capability {}", .capability.as_str())]
    UnknownAction {
        capability: Capability,
        action: String,
    },
}

/// Errors raised while loading, running, or supervising a script.
///
/// Every variant maps to a distinct, user-visible condition in the
/// plan/execute/result strip; none is silently swallowed.
#[derive(Debug, thiserror::Error)]
pub enum AutomationError {
    /// The script failed to compile or its chunk name was invalid.
    #[error("script failed to compile: {0}")]
    Compile(String),
    /// The script ran and raised a Lua error, including permission
    /// denials surfaced as typed errors on the script side.
    #[error("script error: {0}")]
    Script(String),
    /// The script exceeded its execution budget and was aborted.
    #[error("script exceeded its execution timeout")]
    Timeout,
    /// The scripts directory could not be synced (hot reload).
    #[error(transparent)]
    Sync(#[from] SyncError),
}

impl AutomationError {
    /// Stable machine-readable kind, used by the host API on the Lua side
    /// and by the shell's plan strip.
    pub fn kind(&self) -> &'static str {
        match self {
            AutomationError::Compile(_) => "compile",
            AutomationError::Script(_) => "script",
            AutomationError::Timeout => "timeout",
            AutomationError::Sync(_) => "sync",
        }
    }
}

impl From<mlua::Error> for AutomationError {
    fn from(err: mlua::Error) -> Self {
        match err {
            mlua::Error::RuntimeError(msg) => AutomationError::Script(msg),
            other => AutomationError::Script(other.to_string()),
        }
    }
}

/// The typed permission error a denied script sees from Lua:
/// `automation.denied` errors carry the capability name.
pub const DENIED_ERROR_TAG: &str = "automation.denied";

/// One recorded capability invocation, for the plan/execute/result strip.
/// Serialized into automation audit records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct InvocationRecord {
    /// Capability namespace, e.g. `"files"`.
    pub capability: String,
    /// Action name within the capability, e.g. `"watch"`.
    pub action: String,
    /// `"ok"` or the [`AutomationError::kind`] of the outcome.
    pub outcome: String,
}

/// Accumulates invocation outcomes for one script run.
#[derive(Debug, Default)]
pub struct InvocationLog {
    records: Vec<InvocationRecord>,
}

impl InvocationLog {
    pub fn push(&mut self, record: InvocationRecord) {
        self.records.push(record);
    }

    pub fn records(&self) -> &[InvocationRecord] {
        &self.records
    }
}

/// Render a [`BridgeError`] as the typed Lua error string scripts match
/// against (`automation.denied: <capability>` for denials).
pub fn bridge_error_to_lua_string(err: &BridgeError) -> String {
    match err {
        BridgeError::Denied(cap) => format!("{DENIED_ERROR_TAG}: {}", cap.as_str()),
        other => other.to_string(),
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_wire_names_round_trip() {
        for cap in [
            Capability::Files,
            Capability::Events,
            Capability::Timers,
            Capability::Ui,
            Capability::Ai,
        ] {
            assert_eq!(Capability::parse(cap.as_str()), Some(cap));
            assert_eq!(cap.to_string(), cap.as_str());
        }
        assert_eq!(Capability::parse("no-such-capability"), None);
    }

    #[test]
    fn denied_bridge_error_carries_the_typed_tag() {
        let err = BridgeError::Denied(Capability::Ai);
        assert_eq!(bridge_error_to_lua_string(&err), "automation.denied: ai");
        // Non-denial errors keep their plain display, no tag.
        let err = BridgeError::Failed {
            capability: Capability::Files,
            action: "watch".into(),
            message: "disk full".into(),
        };
        assert!(bridge_error_to_lua_string(&err).contains("disk full"));
        assert!(!bridge_error_to_lua_string(&err).starts_with(DENIED_ERROR_TAG));
    }

    #[test]
    fn error_kinds_are_stable() {
        assert_eq!(AutomationError::Timeout.kind(), "timeout");
        assert_eq!(
            AutomationError::Compile("bad chunk".into()).kind(),
            "compile"
        );
        assert_eq!(AutomationError::Script("boom".into()).kind(), "script");
    }

    #[test]
    fn invocation_log_preserves_order() {
        let mut log = InvocationLog::default();
        log.push(InvocationRecord {
            capability: "timers".into(),
            action: "schedule".into(),
            outcome: "ok".into(),
        });
        log.push(InvocationRecord {
            capability: "files".into(),
            action: "watch".into(),
            outcome: "denied".into(),
        });
        assert_eq!(log.records().len(), 2);
        assert_eq!(log.records()[0].capability, "timers");
        assert_eq!(log.records()[1].outcome, "denied");
    }
}
