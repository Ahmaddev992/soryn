//! Core-layer error taxonomy. Every failure mode a plan, a capability, or a
//! permission check can produce is a typed variant — no stringly errors.

use crate::permission::Scope;

/// Result alias for core-layer operations.
pub type CoreResult<T> = Result<T, CoreError>;

#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum CoreError {
    /// The planner could not derive any executable steps from the intent.
    #[error("intent could not be parsed into a plan")]
    UnknownIntent,

    /// The requested capability is not in the registry.
    #[error("unknown capability: {name}")]
    UnknownCapability { name: String },

    /// A capability with this name is already registered.
    #[error("capability already registered: {name}")]
    DuplicateCapability { name: String },

    /// The principal lacks a required scope; the capability did not run.
    #[error("permission denied for capability '{capability}': missing scope '{scope}'")]
    PermissionDenied { capability: String, scope: Scope },

    /// The capability ran and failed; `message` is the handler's own words.
    #[error("capability '{capability}' failed: {message}")]
    CapabilityFailed { capability: String, message: String },

    /// A plan step names a capability whose schema rejected the input.
    #[error("plan is invalid: {0}")]
    InvalidPlan(String),

    /// A settings-store operation failed; `source` carries the typed
    /// settings failure (read, parse, serialize, or write).
    #[error("settings error: {0}")]
    Settings(#[from] crate::settings::SettingsError),
}
