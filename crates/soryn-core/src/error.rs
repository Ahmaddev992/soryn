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

    /// The capability requires a tier the install's entitlement does not
    /// grant (D6.2): a Pro-locked capability invoked on free tier. The
    /// capability did not run. Never locks user data — only Pro-locked
    /// capabilities carry the requirement.
    #[error(
        "tier denied for capability '{capability}': requires '{required}' tier, install is '{current}'"
    )]
    TierDenied {
        capability: String,
        required: crate::settings::Tier,
        current: crate::settings::Tier,
    },

    /// A signed admin policy (D8.2) denies this invocation: the
    /// capability did not run, regardless of what scopes and tier would
    /// have allowed. `rule` names the matched deny rule — policy denial
    /// is machine-level authority, checked first at `invoke`.
    #[error("policy '{policy_id}' denies capability '{capability}': rule {rule}")]
    PolicyDenied {
        capability: String,
        policy_id: String,
        rule: String,
    },

    /// The user's own capability policy (0.4 D6.2) denies this
    /// invocation: a `deny` effect the user authored in the settings
    /// surface matched the capability at the shared gate. Distinct from
    /// [`CoreError::PolicyDenied`] — the admin's restriction and the
    /// user's own are different voices, and the surfaces name which one
    /// spoke.
    #[error("capability policy denies '{capability}': the '{pattern}' rule is set to deny")]
    CapabilityPolicyDenied { capability: String, pattern: String },

    /// The user's capability policy (0.4 D6.2) sets this capability to
    /// `ask`: the invocation is refused with this typed error until the
    /// capability is approved for this session
    /// (`registry.approve_capability_ask`) — the approval-bridge flow
    /// surfaces the prompt. The capability did not run.
    #[error(
        "capability '{capability}' asks for approval — approve it once for this session or set its policy to allow"
    )]
    CapabilityPolicyAsk { capability: String },
}
