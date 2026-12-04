//! Plugin-host error taxonomy.
//!
//! House discipline (spec: art_oGldoTy8, "Ground rules"): every error type
//! carries a stable [`PluginError::kind`] tag; quota breaches and denials
//! are structured errors — never panics, never string-only. A quota breach
//! produces a [`Suspension`]: the *plugin* is suspended, the host is not.

/// Stable tag prefix marking a suspension raised into a running script.
///
/// The host throws this tag as a Rhai runtime error and recovers the
/// structured [`SuspensionReason`] from it on the Rust side — the same
/// recover-from-message pattern the automation host uses for timeouts,
/// kept typed end to end (no string-only loss of structure).
pub const SUSPENDED_TAG: &str = "soryn.suspended";

/// Stable tag a script sees when the bridge denies a capability: the
/// error message is `plugin.denied: <capability>`.
pub const DENIED_ERROR_TAG: &str = "plugin.denied";

/// Why a plugin was suspended. Each reason is a distinct, machine-readable
/// quota class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuspensionReason {
    /// Rhai operation budget exhausted (`set_max_operations`).
    OperationBudget,
    /// Wall-clock budget exhausted (the `on_progress` check and the
    /// deadline re-check at every host-call entry).
    WallClock,
    /// Host-side call counter exceeded (`quota.host_calls`).
    HostCallBudget,
    /// The queued-command record for this run exceeded its bound.
    CommandQueue,
    /// More timers scheduled than the quota allows.
    TimerBudget,
    /// More event subscriptions than the quota allows.
    SubscriptionBudget,
    /// Call-depth limit (`set_max_call_levels`) — suspended rather than
    /// surfaced as a plain script error so runaway recursion is a quota
    /// outcome, not a crash-shaped one.
    CallLevels,
}

impl SuspensionReason {
    /// Stable machine-readable kind, used in the plan strip and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            SuspensionReason::OperationBudget => "quota.operations",
            SuspensionReason::WallClock => "quota.wall_clock",
            SuspensionReason::HostCallBudget => "quota.host_calls",
            SuspensionReason::CommandQueue => "quota.queue",
            SuspensionReason::TimerBudget => "quota.timers",
            SuspensionReason::SubscriptionBudget => "quota.subscriptions",
            SuspensionReason::CallLevels => "quota.call_levels",
        }
    }

    /// The tag thrown into the script for this reason; recovered by
    /// [`SuspensionReason::from_tag`].
    pub fn tag(&self) -> String {
        format!("{}:{}", SUSPENDED_TAG, self.kind())
    }

    /// Recover the reason from a tag thrown into a script.
    pub fn from_tag(tag: &str) -> Option<SuspensionReason> {
        let reason = tag.strip_prefix(&format!("{SUSPENDED_TAG}:"))?;
        match reason {
            "quota.operations" => Some(SuspensionReason::OperationBudget),
            "quota.wall_clock" => Some(SuspensionReason::WallClock),
            "quota.host_calls" => Some(SuspensionReason::HostCallBudget),
            "quota.queue" => Some(SuspensionReason::CommandQueue),
            "quota.timers" => Some(SuspensionReason::TimerBudget),
            "quota.subscriptions" => Some(SuspensionReason::SubscriptionBudget),
            "quota.call_levels" => Some(SuspensionReason::CallLevels),
            _ => None,
        }
    }
}

impl std::fmt::Display for SuspensionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind())
    }
}

/// A structured suspension: the plugin stopped consuming quota and will
/// not run again until the host reinstates it. Recorded, never panicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suspension {
    /// Plugin name from the manifest.
    pub plugin: String,
    /// Which quota was breached.
    pub reason: SuspensionReason,
}

impl Suspension {
    pub fn kind(&self) -> &'static str {
        self.reason.kind()
    }
}

impl std::fmt::Display for Suspension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "plugin '{}' suspended: {}", self.plugin, self.reason)
    }
}

/// Why a bridge rejected an invocation. Typed end to end — Rhai errors
/// can carry structure, so no string-tag workaround is needed on the
/// Rust side (the script side sees the [`DENIED_ERROR_TAG`] message).
#[derive(Debug, thiserror::Error)]
pub enum PluginBridgeError {
    /// The permission gate denied this capability for the plugin.
    #[error("capability not granted: {capability}")]
    Denied { capability: String },
    /// The capability was granted but the host call failed.
    #[error("capability {capability} action {action:?} failed: {message}")]
    Failed {
        capability: String,
        action: String,
        message: String,
    },
    /// The action is not part of the capability's host API.
    #[error("unknown action {action:?} on capability {capability}")]
    UnknownAction { capability: String, action: String },
}

impl PluginBridgeError {
    /// Stable machine-readable kind for the invocation record.
    pub fn kind(&self) -> &'static str {
        match self {
            PluginBridgeError::Denied { .. } => "denied",
            PluginBridgeError::Failed { .. } => "failed",
            PluginBridgeError::UnknownAction { .. } => "unknown_action",
        }
    }
}

/// Render a [`PluginBridgeError`] as the error message a script matches
/// against (`plugin.denied: <capability>` for denials).
pub fn bridge_error_to_rhai_string(err: &PluginBridgeError) -> String {
    match err {
        PluginBridgeError::Denied { capability } => {
            format!("{DENIED_ERROR_TAG}: {capability}")
        }
        other => other.to_string(),
    }
}

/// Errors raised while loading, running, or supervising a plugin.
///
/// Every variant maps to a distinct, user-visible condition in the
/// plan/execute/result strip; none is silently swallowed.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    /// The manifest is missing, malformed, or fails validation.
    #[error("plugin manifest rejected: {0}")]
    Manifest(String),
    /// The plugin script failed to compile.
    #[error("plugin script failed to compile: {0}")]
    Compile(String),
    /// The script ran and raised an error (including typed denials
    /// surfaced to the script side).
    #[error("plugin script error: {0}")]
    Script(String),
    /// A quota was breached and the plugin was suspended.
    #[error("{0}")]
    Suspended(Suspension),
    /// The helper process supervising an untrusted run failed to spawn,
    /// died mid-run, or lost its channel — a D3 supervision failure.
    /// Distinct from `Script`/`Suspended`: the plugin's code may be fine;
    /// the *execution environment* is what failed. The host restarts the
    /// helper and the caller may retry, never silently.
    #[error("plugin helper process failed: {0}")]
    Helper(String),
    /// A plugin package is structurally unusable: bad magic, truncated
    /// framing, a manifest-less archive, a digest mismatch, an escaping
    /// entry path. The reason is in the message; D7.2's signature
    /// verification layers on top of this.
    #[error("plugin package malformed: {0}")]
    Package(String),
    /// A package's signature sidecar failed to parse or carry well-formed
    /// key/signature material: bad JSON, bad hex, a wrong-length key.
    /// Distinct from [`PluginError::SignatureBad`] — this is corruption
    /// of the sidecar itself, not a failed verification.
    #[error("plugin package signature malformed: {0}")]
    SignatureMalformed(String),
    /// The signature does not verify over the package bytes — tampered
    /// or forged. Typed before any plugin code runs (D7.2).
    #[error("plugin package signature does not verify")]
    SignatureBad,
    /// The signature verifies but the signing key is not in the
    /// publisher trust store. The package may still run — helper
    /// process only (D7.2's routing rule).
    #[error("plugin package publisher is not trusted")]
    PublisherUntrusted,
    /// The package was written by a different format version. Distinct
    /// from [`PluginError::Package`] so the UI can say "upgrade SORYN"
    /// instead of "the file is broken".
    #[error("plugin package format version {found} is not supported: this build reads version {supported}")]
    PackageVersion { found: u32, supported: u32 },
    /// The review pipeline's store/flow failed: an unreadable
    /// submission, a dirty package offered for approval, a first-party
    /// gate not passed, a double approval. Distinct from `Package` —
    /// the pipeline's state, not the package bytes, is what failed.
    #[error("plugin review pipeline: {0}")]
    ReviewFlow(String),
    /// The catalog manifest (D7.4) is malformed or fails validation:
    /// bad JSON, an entry with an empty field or a malformed digest.
    /// Distinct from [`PluginError::Package`] — the listing, not a
    /// package, is what failed.
    #[error("plugin catalog manifest: {0}")]
    Catalog(String),
    /// The catalog manifest was written by a different format version.
    /// Distinct from [`PluginError::Catalog`] so the panel can say
    /// "upgrade SORYN" instead of "the catalog is broken".
    #[error("catalog manifest format version {found} is not supported: this build reads version {supported}")]
    CatalogVersion { found: u32, supported: u32 },
    /// A catalog install was offered a package with no signature
    /// sidecar. The helper-process path exists for plugins the user
    /// sideloads; the first-party catalog never vouches for unsigned
    /// code, so the install is refused rather than downgraded.
    #[error("catalog package has no publisher signature — refusing install")]
    CatalogUnsigned,
    /// The fetched package's SHA-256 did not match the catalog entry's
    /// pinned digest. Checked first in the install gate, before any
    /// parsing or disk access — a swapped download never gets further.
    #[error(
        "catalog package digest mismatch: entry pins {expected}, fetched bytes hash to {found}"
    )]
    CatalogDigestMismatch { expected: String, found: String },
    /// The package is signed and digests agree, but it is not the
    /// plugin the catalog entry names — a listing that claims one
    /// plugin and ships another.
    #[error("catalog entry says {expected_name} {expected_version}, package is {found_name} {found_version}")]
    CatalogIdentityMismatch {
        expected_name: String,
        expected_version: String,
        found_name: String,
        found_version: String,
    },
    /// D7.5 revenue-split accounting rejected a purchase record or an
    /// attribution: an empty identity field, a malformed digest or
    /// currency code, a non-positive amount. The record is owner
    /// tooling input, not payment data — nothing here touches a
    /// payment processor (the D6.5 boundary).
    #[error("revenue split: {0}")]
    RevenueSplit(String),
    /// A bulk pack-set operation (D8.3) failed at the set level: a
    /// duplicate member name, an empty set, a registry disagreement
    /// after commit. Distinct from [`PluginError::BulkMemberRejected`]
    /// — the set's own consistency, not one member's bytes, is what
    /// failed.
    #[error("bulk pack set: {0}")]
    Bulk(String),
    /// One bulk-set member failed a verification gate, wrapped with the
    /// member's name so a multi-pack deployment names *which* pack
    /// failed *which* gate. The bulk verify-all-then-commit order means
    /// this error is typed before any member was written.
    #[error("bulk set rejected member '{name}': {error}")]
    BulkMemberRejected {
        name: String,
        #[source]
        error: Box<PluginError>,
    },
}

impl PluginError {
    /// Stable machine-readable kind, used by the shell's plan strip and
    /// by the registry integration when mapping to `CapabilityFailed`.
    pub fn kind(&self) -> &'static str {
        match self {
            PluginError::Manifest(_) => "manifest",
            PluginError::Compile(_) => "compile",
            PluginError::Script(_) => "script",
            PluginError::Suspended(_) => "suspended",
            PluginError::Helper(_) => "helper",
            PluginError::Package(_) => "package",
            PluginError::SignatureMalformed(_) => "signature_malformed",
            PluginError::SignatureBad => "signature_bad",
            PluginError::PublisherUntrusted => "publisher_untrusted",
            PluginError::PackageVersion { .. } => "package_version",
            PluginError::ReviewFlow(_) => "review_flow",
            PluginError::Catalog(_) => "catalog",
            PluginError::CatalogVersion { .. } => "catalog_version",
            PluginError::CatalogUnsigned => "catalog_unsigned",
            PluginError::CatalogDigestMismatch { .. } => "catalog_digest_mismatch",
            PluginError::CatalogIdentityMismatch { .. } => "catalog_identity_mismatch",
            PluginError::RevenueSplit(_) => "revenue_split",
            PluginError::Bulk(_) => "bulk",
            PluginError::BulkMemberRejected { .. } => "bulk_member_rejected",
        }
    }

    /// The suspension, if this error is one.
    pub fn suspension(&self) -> Option<&Suspension> {
        match self {
            PluginError::Suspended(suspension) => Some(suspension),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspension_reason_tags_round_trip() {
        for reason in [
            SuspensionReason::OperationBudget,
            SuspensionReason::WallClock,
            SuspensionReason::HostCallBudget,
            SuspensionReason::CommandQueue,
            SuspensionReason::TimerBudget,
            SuspensionReason::SubscriptionBudget,
            SuspensionReason::CallLevels,
        ] {
            let tag = reason.tag();
            assert!(tag.starts_with(SUSPENDED_TAG));
            assert_eq!(SuspensionReason::from_tag(&tag), Some(reason.clone()));
            assert_eq!(reason.kind(), reason.to_string());
        }
        assert_eq!(SuspensionReason::from_tag("soryn.suspended:nope"), None);
        assert_eq!(SuspensionReason::from_tag("unrelated"), None);
    }

    #[test]
    fn error_kinds_are_stable() {
        let suspension = Suspension {
            plugin: "demo".into(),
            reason: SuspensionReason::OperationBudget,
        };
        assert_eq!(PluginError::Suspended(suspension).kind(), "suspended");
        assert_eq!(PluginError::Manifest("bad".into()).kind(), "manifest");
        assert_eq!(PluginError::Compile("bad".into()).kind(), "compile");
        assert_eq!(PluginError::Script("boom".into()).kind(), "script");
    }

    #[test]
    fn denied_bridge_error_carries_the_typed_tag() {
        let err = PluginBridgeError::Denied {
            capability: "fs".into(),
        };
        assert_eq!(bridge_error_to_rhai_string(&err), "plugin.denied: fs");
        assert_eq!(err.kind(), "denied");

        let err = PluginBridgeError::Failed {
            capability: "fs".into(),
            action: "read".into(),
            message: "disk full".into(),
        };
        assert!(bridge_error_to_rhai_string(&err).contains("disk full"));
        assert!(!bridge_error_to_rhai_string(&err).starts_with(DENIED_ERROR_TAG));
    }
}
