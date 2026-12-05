//! The user's capability policy (0.4 D6.2): per-capability allow/deny/ask
//! effects the user authors in the settings surface, stored machine-local
//! in `soryn.toml` like every other setting, and enforced at
//! `registry.invoke` — the same single gate the palette, chat, plan
//! execution, and the automation bridge all drive.
//!
//! This is deliberately a different trust object from the admin policy
//! (`crate::policy`): the admin policy is a *signed restriction* that
//! binds the user and can never be lifted from inside the app, while
//! this policy is the *user's own* expression of what each capability may
//! do on their machine. The two layers compose at the gate in authority
//! order — the admin's deny rules first (they bind regardless), then the
//! user's effect:
//!
//! - `Deny` refuses the invocation with a typed error, no matter what
//!   scopes and tier would have allowed.
//! - `Ask` refuses with a typed *ask* error until the capability is
//!   approved for this session (`registry.approve_capability_ask`) —
//!   the approval-bridge flow surfaces the prompt. The approval is
//!   deliberately session-scoped, never persisted: the persisted choice
//!   is an explicit edit of the policy itself (set it to `Allow`).
//! - `Allow` records the user's intent and lets the ordinary gates
//!   (scopes, tier) decide from there — it grants nothing on its own,
//!   so it can never be read as a second permission store.
//!
//! An unlisted capability behaves exactly as before the policy existed:
//! the zero-policy state is the historical state, so no migration is
//! needed and nothing can lock the machine out of its own app.

use serde::{Deserialize, Serialize};

/// The list cap (D6.2): the settings section stays bounded — creation
/// past the cap is a typed error, never a silent drop.
pub const CAPABILITY_POLICIES_CAP: usize = 64;

/// What the user's policy does for a capability it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyEffect {
    /// The user's explicit no-prompt state: the ordinary gates (scopes,
    /// tier, admin policy) decide, as they always have. Grants nothing.
    Allow,
    /// The invocation is refused at the gate, typed, before the
    /// capability ever runs.
    Deny,
    /// The invocation is refused with a typed ask error until approved
    /// for the session through the approval bridge.
    Ask,
}

impl PolicyEffect {
    /// The wire/display word the settings surface and denial messages
    /// use — the same string serde writes to `soryn.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            PolicyEffect::Allow => "allow",
            PolicyEffect::Deny => "deny",
            PolicyEffect::Ask => "ask",
        }
    }
}

/// One authored entry: the capability the effect applies to, and the
/// effect. The name is an exact capability name (`chat.respond`) or a
/// prefix glob with a trailing `*` (`fs.*`) — the same matcher the
/// admin policy's `PolicyRule` uses, so a user can reason about both
/// surfaces with one mental model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityPolicyEntry {
    pub capability: String,
    pub effect: PolicyEffect,
}

impl CapabilityPolicyEntry {
    /// Validate the entry's shape: the capability name is trimmed and
    /// non-empty. Any deeper validation is deliberate-omission: an
    /// unknown name is a policy for a capability that is not registered
    /// *yet* — plugins and packs register at runtime, and a policy that
    /// outlives its capability must keep meaning something when the
    /// capability returns.
    pub fn validated(mut self) -> Result<Self, UserPolicyError> {
        if self.capability.trim().is_empty() {
            return Err(UserPolicyError::BlankCapability);
        }
        self.capability = self.capability.trim().to_string();
        Ok(self)
    }
}

/// Typed failures for policy authoring (settings CRUD). Its own enum on
/// the `SettingsError` sibling pattern; carried inside
/// `SettingsError::InvalidCapabilityPolicy` so the settings bridge
/// surfaces the reason.
#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum UserPolicyError {
    #[error("capability policy needs a capability name")]
    BlankCapability,
    #[error(
        "capability policy for '{0}' already exists — replace it instead of adding a duplicate"
    )]
    Duplicate(String),
    #[error("capability policy list is full: {CAPABILITY_POLICIES_CAP} entries is the cap")]
    ListFull,
    #[error("capability policy for '{0}' is not in the list")]
    Missing(String),
}

/// The user's policy as a whole, in the settings' stored order —
/// first matching entry decides, so a specific rule can override a
/// broad glob by sitting in front of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserPolicy {
    entries: Vec<CapabilityPolicyEntry>,
}

impl UserPolicy {
    /// Construct from validated entries.
    pub fn new(entries: Vec<CapabilityPolicyEntry>) -> Self {
        Self { entries }
    }

    /// The first entry that names `capability` (exact or trailing-`*`
    /// glob), if any. Order is the stored order — the author's.
    pub fn decides(&self, capability: &str) -> Option<&CapabilityPolicyEntry> {
        self.entries
            .iter()
            .find(|entry| match entry.capability.strip_suffix('*') {
                Some(prefix) => capability.starts_with(prefix),
                None => entry.capability == capability,
            })
    }

    /// The entries as stored (for the editor to render).
    pub fn entries(&self) -> &[CapabilityPolicyEntry] {
        &self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(capability: &str, effect: PolicyEffect) -> CapabilityPolicyEntry {
        CapabilityPolicyEntry {
            capability: capability.to_string(),
            effect,
        }
    }

    #[test]
    fn exact_and_glob_names_match_first_entry_wins() {
        let policy = UserPolicy::new(vec![
            entry("chat.respond", PolicyEffect::Ask),
            entry("fs.*", PolicyEffect::Deny),
        ]);
        assert_eq!(
            policy.decides("chat.respond").map(|e| e.effect),
            Some(PolicyEffect::Ask)
        );
        assert_eq!(
            policy.decides("fs.watch").map(|e| e.effect),
            Some(PolicyEffect::Deny)
        );
        assert_eq!(policy.decides("search.query"), None);
    }

    #[test]
    fn specific_rule_before_glob_overrides_it() {
        let policy = UserPolicy::new(vec![
            entry("fs.read", PolicyEffect::Allow),
            entry("fs.*", PolicyEffect::Deny),
        ]);
        assert_eq!(
            policy.decides("fs.read").map(|e| e.effect),
            Some(PolicyEffect::Allow)
        );
        assert_eq!(
            policy.decides("fs.write").map(|e| e.effect),
            Some(PolicyEffect::Deny)
        );
    }

    #[test]
    fn blank_capability_is_typed() {
        let error = entry("  ", PolicyEffect::Allow).validated().unwrap_err();
        assert!(matches!(error, UserPolicyError::BlankCapability));
    }

    #[test]
    fn validated_entry_is_trimmed() {
        let validated = entry("  chat.respond  ", PolicyEffect::Ask)
            .validated()
            .expect("valid");
        assert_eq!(validated.capability, "chat.respond");
    }

    #[test]
    fn effect_wire_words_are_lowercase() {
        assert_eq!(PolicyEffect::Allow.as_str(), "allow");
        assert_eq!(PolicyEffect::Deny.as_str(), "deny");
        assert_eq!(PolicyEffect::Ask.as_str(), "ask");
        // The wire word round-trips through serde — the settings file
        // and the display share one vocabulary.
        assert_eq!(
            serde_json::from_str::<PolicyEffect>("\"deny\"").expect("parse"),
            PolicyEffect::Deny
        );
    }

    #[test]
    fn empty_policy_decides_nothing() {
        assert_eq!(UserPolicy::default().decides("chat.respond"), None);
    }
}
