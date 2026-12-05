//! SORYN core — the orchestrator spine.
//!
//! The hub of the four-beat loop (intent → plan → execute → learn):
//! a capability registry with typed metadata, the permission model
//! gating every invoke, an LLM-agnostic planner contract with a
//! deterministic stage-0 fallback, and an execute loop that records
//! a trace the shell can show in the plan/execute/result strip.

pub mod capability;
pub mod capability_policy;
pub mod checkout;
pub mod config_path;
pub mod engine;
pub mod entitlement;
pub mod error;
pub mod license;
pub mod permission;
pub mod permission_prompts;
pub mod planner;
pub mod policy;
pub mod registry;
pub mod search_transfer;
pub mod settings;
pub mod settings_transfer;
pub mod streaming;

pub use capability::{
    parse_input, CapabilityMetadata, HandlerFn, HandlerFuture, RegisteredCapability,
};
pub use capability_policy::{CapabilityPolicyEntry, PolicyEffect, UserPolicy};
pub use checkout::{
    import_license_bytes, open_checkout, resolve_checkout_url, tier_after_import, CheckoutError,
    CheckoutOutcome, ImportError, ImportOutcome, LicenseDestination, CHECKOUT_URL_ENV,
    CHECKOUT_URL_KEY,
};
pub use engine::{ExecutionRecord, ExecutionReport, Executor, RunStatus, StepOutcome};
pub use entitlement::{EntitlementState, Entitlements};
pub use error::{CoreError, CoreResult};
pub use license::{
    FreeReason, LicenseError, LicenseFile, LicensePayload, LicenseState, LicenseTier,
    LicenseValidator,
};
pub use permission::{PendingGrant, PermissionStore, Principal, Scope};
pub use permission_prompts::{
    decide_permission_prompt, enforce_permission_prompt, file_permission_prompts,
    PermissionGrantRecord, PermissionPromptDecision, PermissionPromptError, PermissionSubject,
    PermissionSubjectKind, PERMISSION_GRANTS_CAP,
};
pub use planner::{validate_plan, FallbackPlanner, Intent, Plan, PlanStep, Planner};
pub use policy::{
    evaluate_policy_from_env, migrate_policy_payload, sign_policy, EnforcedPolicy, MigratedPolicy,
    PolicyError, PolicyFile, PolicyInactiveReason, PolicyPayload, PolicyRule, PolicyState,
    PolicyValidator,
};
pub use registry::{
    grant_scope, install_entitlements, install_policy, install_user_policy, CapabilityRegistry,
};
pub use search_transfer::{
    apply_saved_search_snippet, export_saved_search_snippet_bytes,
    verify_saved_search_snippet_bytes, SavedSearchSnippet, SavedSearchSnippetError,
    SAVED_SEARCH_SNIPPET_VERSION,
};
pub use settings::{
    FolderStatus, IndexedFolder, SavedSearch, SearchHistoryEntry, Settings, SettingsStore, Tier,
};
pub use settings_transfer::{
    apply_imported_settings, export_settings_bytes, verify_settings_bytes, SettingsTransferError,
};
pub use streaming::{CapabilityStream, StreamEvent, StreamHandlerFn, STREAM_CHANNEL_CAPACITY};

use serde::Serialize;

/// Identity card for a SORYN component, as the shell status line reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComponentInfo {
    pub name: &'static str,
    pub version: &'static str,
}

/// This orchestrator's identity card.
pub fn info() -> ComponentInfo {
    ComponentInfo {
        name: "soryn-core",
        version: env!("CARGO_PKG_VERSION"),
    }
}

/// Crate version, reported by the shell status line.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!version().is_empty());
        assert_eq!(info().name, "soryn-core");
    }

    #[tokio::test]
    async fn async_smoke() {
        // The orchestrator runs on tokio; prove the runtime links cleanly.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        })
        .await
        .expect("tokio runtime functional");
    }
}
