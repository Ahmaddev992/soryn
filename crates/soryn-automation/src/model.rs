//! The automation data model (D3.1): a named script, a trigger, and a
//! scope/permission declaration, in a versioned machine-local manifest.
//!
//! An [`Automation`] is what the runtime runs; an
//! [`AutomationManifest`] is what the disk stores. The split keeps the
//! wire format versioned independently of the in-memory model: 0.5 can
//! migrate manifests without touching the runtime.
//!
//! Validation happens at load, before anything executes — an invalid
//! automation is rejected typed ([`LoadError`]) and never reaches the
//! LuaJIT sandbox.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::Capability;

/// The manifest format version this build writes and accepts.
///
/// Bump when the manifest shape changes; a stored manifest with a
/// different version is a typed load error, not a silent reinterpretation.
pub const MANIFEST_FORMAT_VERSION: u32 = 1;

/// When an automation fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Trigger {
    /// Fires when the user (or a plan step) runs it explicitly.
    Manual,
    /// Fires on a machine-local schedule; `schedule` is the cron-like
    /// expression the scheduler owns (D3.4 wires the parser and clock).
    Schedule {
        /// The schedule expression, e.g. `"0 9 * * *"` — non-empty.
        schedule: String,
    },
    /// Fires on filesystem events under `path`; only the declared event
    /// kinds fire the automation (D3.4 wires the watch pipeline).
    FileEvent {
        /// The watched path exactly as declared — non-empty.
        path: String,
        /// Which event kinds fire the automation.
        events: Vec<FileEventKind>,
    },
    /// Fires when a capability the automation subscribes to emits an
    /// event for `action`.
    CapabilityEvent {
        /// The capability whose event stream is subscribed — non-empty.
        capability: String,
        /// The action within that capability's stream — non-empty.
        action: String,
    },
}

impl Trigger {
    /// Stable kind tag, used by the audit trail and the settings surface.
    pub fn kind(&self) -> &'static str {
        match self {
            Trigger::Manual => "manual",
            Trigger::Schedule { .. } => "schedule",
            Trigger::FileEvent { .. } => "file-event",
            Trigger::CapabilityEvent { .. } => "capability-event",
        }
    }

    /// D3.2: the dry-run fires this instead of a hardcoded Manual
    /// event — a synthetic event whose payload agrees with the
    /// declared trigger, so [`crate::runner`]'s match admits it for
    /// every trigger kind. For a file-event trigger the first
    /// declared kind fires (build() refuses an empty set).
    pub fn synthetic_event(&self) -> TriggerEvent {
        match self {
            Trigger::Manual => TriggerEvent::Manual,
            Trigger::Schedule { schedule } => TriggerEvent::Schedule {
                schedule: schedule.clone(),
            },
            Trigger::FileEvent { path, events } => TriggerEvent::FileEvent {
                path: path.clone(),
                kind: events.first().copied().unwrap_or(FileEventKind::Created),
            },
            Trigger::CapabilityEvent { capability, action } => TriggerEvent::CapabilityEvent {
                capability: capability.clone(),
                action: action.clone(),
            },
        }
    }
}

/// The filesystem event kinds a file-event trigger can declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileEventKind {
    /// A file was created under the watched path.
    Created,
    /// A file was modified under the watched path.
    Modified,
    /// A file was deleted under the watched path.
    Deleted,
}

impl FileEventKind {
    /// Stable wire name, matching the watch pipeline's event vocabulary.
    pub fn as_str(&self) -> &'static str {
        match self {
            FileEventKind::Created => "created",
            FileEventKind::Modified => "modified",
            FileEventKind::Deleted => "deleted",
        }
    }
}

impl fmt::Display for FileEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One event that may fire an automation, as the trigger sources emit
/// them. The runner matches an event against the automation's declared
/// [`Trigger`] before running anything (D3.4 owns the real sources).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TriggerEvent {
    /// The automation was run explicitly.
    Manual,
    /// The scheduler fired the named schedule.
    Schedule { schedule: String },
    /// A filesystem event occurred at `path`.
    FileEvent { path: String, kind: FileEventKind },
    /// A capability emitted an event for `action`.
    CapabilityEvent { capability: String, action: String },
}

impl TriggerEvent {
    /// Stable kind tag, matching [`Trigger::kind`] for the same shape.
    pub fn kind(&self) -> &'static str {
        match self {
            TriggerEvent::Manual => "manual",
            TriggerEvent::Schedule { .. } => "schedule",
            TriggerEvent::FileEvent { .. } => "file-event",
            TriggerEvent::CapabilityEvent { .. } => "capability-event",
        }
    }
}

/// An automation: the named script plus its manifest, as the runtime
/// holds it after a validated load.
#[derive(Debug, Clone, PartialEq)]
pub struct Automation {
    /// The automation's name — also the script file stem and the audit
    /// trail's actor id.
    pub name: String,
    /// When the automation fires.
    pub trigger: Trigger,
    /// The capabilities the automation declares; the grant list wired at
    /// approval time must cover these or the bridge denies the call.
    pub capabilities: Vec<Capability>,
    /// The LuaJIT script source.
    pub script: String,
}

impl Automation {
    /// The disk manifest for this automation.
    pub fn manifest(&self) -> AutomationManifest {
        AutomationManifest {
            format_version: MANIFEST_FORMAT_VERSION,
            name: self.name.clone(),
            trigger: self.trigger.clone(),
            capabilities: self
                .capabilities
                .iter()
                .map(|cap| cap.as_str().to_string())
                .collect(),
        }
    }

    /// Validate the automation in memory: name and trigger fields. The
    /// declared capabilities are already typed `Capability` values — wire
    /// names are validated when a manifest parses (see
    /// [`validate_manifest`]). Load paths run this before any execution.
    pub fn validate(&self) -> Result<(), LoadError> {
        validate_name(&self.name)?;
        validate_trigger_named(&self.name, &self.trigger)
    }
}

/// The versioned on-disk manifest, one JSON file per automation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutomationManifest {
    /// See [`MANIFEST_FORMAT_VERSION`].
    pub format_version: u32,
    /// The automation's name; also the stem of the paired `.lua` script.
    pub name: String,
    /// When the automation fires.
    pub trigger: Trigger,
    /// Declared capability wire names; unknown names are a typed load
    /// error, never a silent grant.
    pub capabilities: Vec<String>,
}

/// Why a load refused an automation. Every variant is user-visible and
/// typed: a rejected automation never executes.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// The automations directory could not be read.
    #[error("failed to read automations directory {dir:?}: {source}")]
    ReadDir { dir: String, source: std::io::Error },
    /// A manifest or script file could not be read.
    #[error("failed to read {path:?}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    /// A file could not be written or replaced.
    #[error("failed to write {path:?}: {source}")]
    Write {
        path: String,
        source: std::io::Error,
    },
    /// No manifest exists for the requested name.
    #[error("no automation named {name:?} ({expected})")]
    ManifestMissing { name: String, expected: String },
    /// The manifest is not valid JSON.
    #[error("automation {name:?} has a malformed manifest: {source}")]
    ParseManifest {
        name: String,
        source: serde_json::Error,
    },
    /// The manifest was written by an incompatible format version.
    #[error("automation {name:?} uses manifest format {found}, supported: {supported}")]
    UnsupportedVersion {
        name: String,
        found: u32,
        supported: u32,
    },
    /// The name is empty, too long, or not a safe file stem.
    #[error("automation name {name:?} is invalid: {reason}")]
    InvalidName { name: String, reason: String },
    /// The trigger is structurally invalid (empty path, empty schedule…).
    #[error("automation {name:?} has an invalid {kind} trigger: {reason}")]
    InvalidTrigger {
        name: String,
        kind: &'static str,
        reason: String,
    },
    /// The manifest declares a capability the registry does not know.
    #[error("automation {name:?} declares unknown capability {capability:?}")]
    UndeclaredCapability { name: String, capability: String },
    /// The manifest has no paired script file.
    #[error("automation {name:?} has no script file ({expected})")]
    ScriptMissing { name: String, expected: String },
}

impl LoadError {
    /// Stable machine-readable kind, for status lines and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            LoadError::ReadDir { .. } | LoadError::Read { .. } | LoadError::Write { .. } => "io",
            LoadError::ManifestMissing { .. } => "manifest-missing",
            LoadError::ParseManifest { .. } => "manifest-parse",
            LoadError::UnsupportedVersion { .. } => "manifest-version",
            LoadError::InvalidName { .. } => "invalid-name",
            LoadError::InvalidTrigger { .. } => "invalid-trigger",
            LoadError::UndeclaredCapability { .. } => "undeclared-capability",
            LoadError::ScriptMissing { .. } => "script-missing",
        }
    }
}

/// Maximum automation-name length — file-stem sized, audit-line friendly.
const MAX_NAME_LEN: usize = 64;

/// Validate an automation name: non-empty, bounded, and a safe file stem
/// on every platform (no separators, no traversal).
fn validate_name(name: &str) -> Result<(), LoadError> {
    let reason = if name.is_empty() {
        Some("name is empty".to_string())
    } else if name.len() > MAX_NAME_LEN {
        Some(format!("name is longer than {MAX_NAME_LEN} bytes"))
    } else if name.contains('/') || name.contains('\\') || name.contains("..") {
        Some("name must not contain path separators or '..'".to_string())
    } else if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some("name must be ASCII letters, digits, '-' or '_'".to_string())
    } else {
        None
    };
    if let Some(reason) = reason {
        return Err(LoadError::InvalidName {
            name: name.to_string(),
            reason,
        });
    }
    Ok(())
}

/// Validate the trigger's own fields (D3.4 owns schedule-expression and
/// watched-path semantics; this checks the structure is loadable).
fn validate_trigger(trigger: &Trigger) -> Result<(), LoadError> {
    fn non_empty(value: &str, what: &str) -> Result<(), String> {
        if value.trim().is_empty() {
            Err(format!("{what} must not be empty"))
        } else {
            Ok(())
        }
    }
    match trigger {
        Trigger::Manual => Ok(()),
        Trigger::Schedule { schedule } => {
            non_empty(schedule, "schedule").map_err(|reason| LoadError::InvalidTrigger {
                name: String::new(),
                kind: "schedule",
                reason,
            })
        }
        Trigger::FileEvent { path, events } => {
            non_empty(path, "watched path").map_err(|reason| LoadError::InvalidTrigger {
                name: String::new(),
                kind: "file-event",
                reason,
            })?;
            if events.is_empty() {
                return Err(LoadError::InvalidTrigger {
                    name: String::new(),
                    kind: "file-event",
                    reason: "no event kinds declared".to_string(),
                });
            }
            Ok(())
        }
        Trigger::CapabilityEvent { capability, action } => {
            non_empty(capability, "capability").map_err(|reason| LoadError::InvalidTrigger {
                name: String::new(),
                kind: "capability-event",
                reason,
            })?;
            non_empty(action, "action").map_err(|reason| LoadError::InvalidTrigger {
                name: String::new(),
                kind: "capability-event",
                reason,
            })?;
            Ok(())
        }
    }
}

/// Parse a manifest plus its script source into a validated
/// [`Automation`]. This is the single validation path both the store and
/// the runtime use — nothing runs before it passes.
pub fn validate_manifest(
    manifest: AutomationManifest,
    script: String,
) -> Result<Automation, LoadError> {
    let name = manifest.name.clone();
    validate_name(&name)?;
    if manifest.format_version != MANIFEST_FORMAT_VERSION {
        return Err(LoadError::UnsupportedVersion {
            name,
            found: manifest.format_version,
            supported: MANIFEST_FORMAT_VERSION,
        });
    }
    validate_trigger_named(&name, &manifest.trigger)?;
    let mut capabilities = Vec::with_capacity(manifest.capabilities.len());
    for wire in &manifest.capabilities {
        let cap = Capability::parse(wire).ok_or_else(|| LoadError::UndeclaredCapability {
            name: name.clone(),
            capability: wire.clone(),
        })?;
        capabilities.push(cap);
    }
    Ok(Automation {
        name,
        trigger: manifest.trigger,
        capabilities,
        script,
    })
}

/// [`validate_trigger`] with the owning automation's name in the error.
fn validate_trigger_named(name: &str, trigger: &Trigger) -> Result<(), LoadError> {
    validate_trigger(trigger).map_err(|err| match err {
        LoadError::InvalidTrigger { kind, reason, .. } => LoadError::InvalidTrigger {
            name: name.to_string(),
            kind,
            reason,
        },
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_trigger_round_trips_through_manifest_json() {
        let automation = Automation {
            name: "nightly-sweep".into(),
            trigger: Trigger::Manual,
            capabilities: vec![Capability::Files, Capability::Ai],
            script: "return 1".into(),
        };
        let manifest = automation.manifest();
        let json = serde_json::to_string(&manifest).unwrap();
        let parsed: AutomationManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, manifest);
        assert_eq!(parsed.format_version, MANIFEST_FORMAT_VERSION);
    }

    #[test]
    fn trigger_kinds_are_stable() {
        assert_eq!(Trigger::Manual.kind(), "manual");
        assert_eq!(
            Trigger::Schedule {
                schedule: "0 9 * * *".into()
            }
            .kind(),
            "schedule"
        );
        assert_eq!(
            Trigger::FileEvent {
                path: "~/Downloads".into(),
                events: vec![FileEventKind::Created]
            }
            .kind(),
            "file-event"
        );
        assert_eq!(
            Trigger::CapabilityEvent {
                capability: "search".into(),
                action: "completed".into()
            }
            .kind(),
            "capability-event"
        );
    }

    #[test]
    fn every_trigger_variant_round_trips_kebab_case() {
        for trigger in [
            Trigger::Manual,
            Trigger::Schedule {
                schedule: "*/5 * * * *".into(),
            },
            Trigger::FileEvent {
                path: "~/Downloads".into(),
                events: vec![
                    FileEventKind::Created,
                    FileEventKind::Modified,
                    FileEventKind::Deleted,
                ],
            },
            Trigger::CapabilityEvent {
                capability: "ocr".into(),
                action: "finished".into(),
            },
        ] {
            let json = serde_json::to_string(&trigger).unwrap();
            let parsed: Trigger = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, trigger);
        }
    }

    #[test]
    fn unknown_capability_wire_name_is_undeclared() {
        let manifest = AutomationManifest {
            format_version: MANIFEST_FORMAT_VERSION,
            name: "net-runner".into(),
            trigger: Trigger::Manual,
            capabilities: vec!["net".into()],
        };
        let err = validate_manifest(manifest, "return 1".into()).unwrap_err();
        assert_eq!(err.kind(), "undeclared-capability");
        assert!(err.to_string().contains("net-runner"));
        assert!(err.to_string().contains("net"));
    }

    #[test]
    fn unsupported_format_version_is_typed() {
        let manifest = AutomationManifest {
            format_version: MANIFEST_FORMAT_VERSION + 1,
            name: "from-the-future".into(),
            trigger: Trigger::Manual,
            capabilities: vec![],
        };
        let err = validate_manifest(manifest, "return 1".into()).unwrap_err();
        assert_eq!(err.kind(), "manifest-version");
    }

    #[test]
    fn invalid_names_are_rejected() {
        for bad in [
            "",
            "has/slash",
            "has\\slash",
            "has..dots",
            "has space",
            "héllo",
        ] {
            let manifest = AutomationManifest {
                format_version: MANIFEST_FORMAT_VERSION,
                name: bad.into(),
                trigger: Trigger::Manual,
                capabilities: vec![],
            };
            assert_eq!(
                validate_manifest(manifest, "return 1".into())
                    .err()
                    .map(|e| e.kind()),
                Some("invalid-name"),
                "{bad:?} should be rejected"
            );
        }
        assert!(validate_name("good-name_1").is_ok());
    }

    #[test]
    fn structurally_invalid_triggers_are_typed() {
        let manifest = AutomationManifest {
            format_version: MANIFEST_FORMAT_VERSION,
            name: "empty-schedule".into(),
            trigger: Trigger::Schedule {
                schedule: "  ".into(),
            },
            capabilities: vec![],
        };
        assert_eq!(
            validate_manifest(manifest, "return 1".into())
                .err()
                .map(|e| e.kind()),
            Some("invalid-trigger")
        );

        let manifest = AutomationManifest {
            format_version: MANIFEST_FORMAT_VERSION,
            name: "no-events".into(),
            trigger: Trigger::FileEvent {
                path: "~/Downloads".into(),
                events: vec![],
            },
            capabilities: vec![],
        };
        assert_eq!(
            validate_manifest(manifest, "return 1".into())
                .err()
                .map(|e| e.kind()),
            Some("invalid-trigger")
        );
    }

    /// D3.2: the dry-run's synthetic event agrees with the declared
    /// trigger for every kind — the same payload agreement
    /// `ensure_trigger_matches` enforces, so a dry run of any
    /// automation is admitted by the runner's trigger gate.
    #[test]
    fn synthetic_events_agree_with_their_declared_triggers() {
        let triggers = vec![
            Trigger::Manual,
            Trigger::Schedule {
                schedule: "0 9 * * *".into(),
            },
            Trigger::FileEvent {
                path: "~/Downloads".into(),
                events: vec![FileEventKind::Modified, FileEventKind::Created],
            },
            Trigger::CapabilityEvent {
                capability: "ocr".into(),
                action: "finished".into(),
            },
        ];
        for trigger in triggers {
            let event = trigger.synthetic_event();
            assert_eq!(event.kind(), trigger.kind(), "{} trigger", trigger.kind());
            // Payload agreement, field by field: the fired schedule is
            // the declared one, the file event is a declared kind under
            // the declared path, the capability event names the
            // declared subscription.
            match (&trigger, &event) {
                (Trigger::Manual, TriggerEvent::Manual) => {}
                (Trigger::Schedule { schedule }, TriggerEvent::Schedule { schedule: fired }) => {
                    assert_eq!(fired, schedule);
                }
                (
                    Trigger::FileEvent { path, events },
                    TriggerEvent::FileEvent {
                        path: fired_path,
                        kind,
                    },
                ) => {
                    assert_eq!(fired_path, path);
                    assert!(events.contains(kind), "fired kind must be declared");
                }
                (
                    Trigger::CapabilityEvent { capability, action },
                    TriggerEvent::CapabilityEvent {
                        capability: fired_capability,
                        action: fired_action,
                    },
                ) => {
                    assert_eq!(fired_capability, capability);
                    assert_eq!(fired_action, action);
                }
                _ => panic!("synthetic event kind diverged from the trigger"),
            }
        }
    }
}
