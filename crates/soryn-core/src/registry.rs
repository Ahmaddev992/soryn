//! The capability registry: every component's work is registered here,
//! and nothing executes from a plan that didn't pass the permission model.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::mpsc;
use tokio::sync::RwLock;
use tracing::instrument;

use crate::capability::{CapabilityMetadata, HandlerFuture, RegisteredCapability};
use crate::entitlement::Entitlements;
use crate::permission::{PermissionStore, Principal, Scope};
use crate::policy::EnforcedPolicy;
use crate::streaming::{CapabilityStream, STREAM_CHANNEL_CAPACITY};
use crate::{CoreError, CoreResult};

/// Registry of what SORYN can do: core built-ins now, native kernels and
/// plugins as later stages register themselves. Shared by `Arc` across the
/// orchestrator; the permission store rides along so invoke can gate.
#[derive(Debug, Default)]
pub struct CapabilityRegistry {
    capabilities: RwLock<HashMap<String, RegisteredCapability>>,
    permissions: Arc<std::sync::RwLock<PermissionStore>>,
    /// The install's entitlement state (D6.2), consulted beside the
    /// scope check on every invoke. Swapped as a whole (license
    /// evaluation happens once at assembly), never mutated in place.
    entitlements: Arc<std::sync::RwLock<Entitlements>>,
    /// The admin policy (D8.2), machine-level authority over what may
    /// invoke what. Checked first — a deny rule binds even when scopes
    /// and tier would both allow the call. Swapped as a whole (policy
    /// evaluation happens once at assembly), never mutated in place.
    policy: Arc<std::sync::RwLock<Option<EnforcedPolicy>>>,
    /// The user's own capability policy (0.4 D6.2), authored in the
    /// settings surface and enforced after the admin policy at the
    /// shared gate. Swapped as a whole (a settings edit rebuilds it),
    /// never mutated in place.
    user_policy: Arc<std::sync::RwLock<Option<crate::capability_policy::UserPolicy>>>,
    /// Session-scoped `ask` approvals (0.4 D6.2): capability names the
    /// user approved through the approval bridge this session. Never
    /// persisted — the persisted choice is an explicit policy edit.
    ask_grants: Arc<std::sync::RwLock<std::collections::HashSet<String>>>,
}

impl CapabilityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a capability; duplicate names are rejected, never shadowed.
    pub async fn register(&self, capability: RegisteredCapability) -> CoreResult<()> {
        let name = capability.metadata.name.clone();
        let mut capabilities = self.capabilities.write().await;
        if capabilities.contains_key(&name) {
            return Err(CoreError::DuplicateCapability { name });
        }
        capabilities.insert(name, capability);
        Ok(())
    }

    /// Every registered capability card, for the planner and the status line.
    pub async fn list(&self) -> Vec<CapabilityMetadata> {
        let capabilities = self.capabilities.read().await;
        let mut cards: Vec<CapabilityMetadata> =
            capabilities.values().map(|c| c.metadata.clone()).collect();
        cards.sort_by(|a, b| a.name.cmp(&b.name));
        cards
    }

    /// The permission store, for granting scopes and approving requests.
    pub fn permissions(&self) -> Arc<std::sync::RwLock<PermissionStore>> {
        Arc::clone(&self.permissions)
    }

    /// The entitlement handle (D6.2), for assembly to install the
    /// license evaluation into. Read side is `current_entitlements`.
    pub fn entitlements(&self) -> Arc<std::sync::RwLock<Entitlements>> {
        Arc::clone(&self.entitlements)
    }

    /// The entitlement state as of this call — the tier check's read side.
    pub fn current_entitlements(&self) -> Entitlements {
        self.entitlements
            .read()
            .expect("entitlement mutex poisoned")
            .clone()
    }

    /// The policy handle (D8.2), for assembly to install the evaluated
    /// admin policy into. Read side is `current_policy`.
    pub fn policy(&self) -> Arc<std::sync::RwLock<Option<EnforcedPolicy>>> {
        Arc::clone(&self.policy)
    }

    /// The enforced policy as of this call — `None` is the unmanaged
    /// state, where invocation is governed by the permission model alone.
    pub fn current_policy(&self) -> Option<EnforcedPolicy> {
        self.policy.read().expect("policy mutex poisoned").clone()
    }

    /// The user-policy handle (0.4 D6.2), for assembly and the settings
    /// bridge to install the authored policy into. Read side is
    /// `current_user_policy`.
    pub fn user_policy(
        &self,
    ) -> Arc<std::sync::RwLock<Option<crate::capability_policy::UserPolicy>>> {
        Arc::clone(&self.user_policy)
    }

    /// The user's policy as of this call — `None` is the zero-policy
    /// state, where every capability is governed by the admin policy,
    /// scopes, and tier exactly as before 0.4.
    pub fn current_user_policy(&self) -> Option<crate::capability_policy::UserPolicy> {
        self.user_policy
            .read()
            .expect("user policy mutex poisoned")
            .clone()
    }

    /// Approve an `ask` policy for `capability` for this session —
    /// the approval bridge's action after the user accepts the prompt.
    /// Session-scoped by design: a restart re-asks, and the persisted
    /// choice is an explicit policy edit (set the capability to
    /// `allow`), not a remembered grant.
    pub fn approve_capability_ask(&self, capability: &str) {
        self.ask_grants
            .write()
            .expect("ask grants mutex poisoned")
            .insert(capability.to_string());
    }

    /// Whether `capability`'s ask effect was approved this session.
    pub fn ask_approved(&self, capability: &str) -> bool {
        self.ask_grants
            .read()
            .expect("ask grants mutex poisoned")
            .contains(capability)
    }

    /// The shared gate sequence (0.4 D1.3): the admin policy's deny
    /// rules first (D8.2 — machine-level authority, checked even when
    /// scopes and tier would allow), then the first missing scope, then
    /// tier. Both invocation transports — one-shot [`invoke`](Self::invoke)
    /// and [`invoke_streaming`](Self::invoke_streaming) — call exactly
    /// this, so a gate change cannot land on one path and miss the other.
    async fn authorized(
        &self,
        name: &str,
        principal: &Principal,
    ) -> CoreResult<RegisteredCapability> {
        let (capability, missing, tier_unmet) = {
            let capabilities = self.capabilities.read().await;
            let capability =
                capabilities
                    .get(name)
                    .ok_or_else(|| CoreError::UnknownCapability {
                        name: name.to_string(),
                    })?;
            let permissions = self
                .permissions
                .read()
                .expect("permission store mutex poisoned");
            let missing = capability
                .metadata
                .required_scopes
                .iter()
                .find(|scope| !permissions.is_granted(principal, scope))
                .cloned();
            let tier_unmet = capability
                .metadata
                .required_tier
                .filter(|tier| !self.current_entitlements().satisfies(Some(*tier)));
            (capability.clone(), missing, tier_unmet)
        };

        // Policy first (D8.2): a signed deny rule binds regardless of
        // what the local permission store or tier entitlement allows —
        // it is the machine's administrator speaking, not the user.
        if let Some(enforced) = self.current_policy() {
            if let Some(rule) = enforced.denies(name, principal) {
                let rule = rule.describe();
                return Err(CoreError::PolicyDenied {
                    capability: name.to_string(),
                    policy_id: enforced.policy_id.clone(),
                    rule,
                });
            }
        }

        // The user's own capability policy second (0.4 D6.2): the
        // effect the user authored in the settings surface, enforced on
        // every invocation path (palette, chat, plan execution, the
        // automation bridge) because every one of them drives this
        // gate. Deny refuses typed; ask refuses until the session
        // approval lands; allow falls through to the ordinary gates.
        if let Some(user_policy) = self.current_user_policy() {
            if let Some(entry) = user_policy.decides(name) {
                match entry.effect {
                    crate::capability_policy::PolicyEffect::Deny => {
                        return Err(CoreError::CapabilityPolicyDenied {
                            capability: name.to_string(),
                            pattern: entry.capability.clone(),
                        });
                    }
                    crate::capability_policy::PolicyEffect::Ask if !self.ask_approved(name) => {
                        return Err(CoreError::CapabilityPolicyAsk {
                            capability: name.to_string(),
                        });
                    }
                    crate::capability_policy::PolicyEffect::Ask
                    | crate::capability_policy::PolicyEffect::Allow => {}
                }
            }
        }

        if let Some(scope) = missing {
            return Err(CoreError::PermissionDenied {
                capability: name.to_string(),
                scope,
            });
        }

        if let Some(required) = tier_unmet {
            return Err(CoreError::TierDenied {
                capability: name.to_string(),
                required,
                current: self.current_entitlements().tier(),
            });
        }

        Ok(capability)
    }

    /// Invoke a capability on behalf of a principal: policy, scope, and
    /// tier gates in the shared [`authorized`](Self::authorized) order,
    /// typed `PermissionDenied` when a required scope is missing, typed
    /// `TierDenied` when the install's entitlement does not satisfy the
    /// capability's tier requirement, handler failure as typed
    /// `CapabilityFailed` — a capability's error message never becomes
    /// an untyped crash.
    #[instrument(name = "registry.invoke", skip(self, input))]
    pub async fn invoke(
        &self,
        name: &str,
        principal: &Principal,
        input: Value,
    ) -> CoreResult<Value> {
        let capability = self.authorized(name, principal).await?;
        capability
            .invoke(input)
            .await
            .map_err(|message| CoreError::CapabilityFailed {
                capability: name.to_string(),
                message,
            })
    }

    /// Invoke a capability as a stream (0.4 D1.3): the same
    /// [`authorized`](Self::authorized) gates — a denial is a typed
    /// `CoreError` returned before any stream exists — then a bounded,
    /// backpressure-aware [`CapabilityStream`] the caller polls.
    /// Capabilities built with a streaming handler emit chunks as they
    /// produce; every other capability runs its one-shot handler and
    /// the stream carries its result as a single final chunk. No
    /// runtime is required: the caller's polling drives the producer,
    /// and dropping the stream cancels it (the producer future frees
    /// its resources at that drop).
    #[instrument(name = "registry.invoke_streaming", skip(self, input))]
    pub async fn invoke_streaming(
        &self,
        name: &str,
        principal: &Principal,
        input: Value,
    ) -> CoreResult<CapabilityStream> {
        let capability = self.authorized(name, principal).await?;
        let (sender, receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let producer: HandlerFuture = match capability.stream_handler() {
            Some(stream) => stream(input, sender.clone()),
            None => {
                // Compat path: the one-shot handler's future is the
                // producer; the shared state machine wraps its result
                // as the single terminal event.
                Box::pin(async move { capability.invoke(input).await })
            }
        };
        Ok(CapabilityStream::new(producer, sender, receiver))
    }
}

/// Grant helper used by the shell/automation host: acquire the permission
/// store and record an approved scope for `principal`.
pub fn grant_scope(registry: &CapabilityRegistry, principal: Principal, scope: Scope) {
    let store = registry.permissions();
    let mut permissions = store.write().expect("permission store mutex poisoned");
    permissions.grant(principal, scope);
}

/// Install the evaluated entitlement (D6.2) on the registry. Shell
/// assembly evaluates the license once (blocking file read, off the
/// async path) and calls this with the result; the default registry is
/// already free, so an install that never evaluates stays free.
pub fn install_entitlements(registry: &CapabilityRegistry, entitlements: Entitlements) {
    let handle = registry.entitlements();
    *handle.write().expect("entitlement mutex poisoned") = entitlements;
}

/// Install the evaluated admin policy (D8.2) on the registry. Shell
/// assembly evaluates the policy file once (blocking file read, off the
/// async path) and calls this with `Some` when a signed, unexpired
/// policy verified — with `None` otherwise (absent, forged, expired):
/// an unenforceable policy is never enforced, only logged. The default
/// registry carries no policy.
pub fn install_policy(registry: &CapabilityRegistry, policy: Option<EnforcedPolicy>) {
    let handle = registry.policy();
    *handle.write().expect("policy mutex poisoned") = policy;
}

/// Install the user's capability policy (0.4 D6.2) on the registry.
/// Shell assembly builds it from the settings store's authored entries
/// once at boot; the settings bridge re-installs after every policy
/// edit, so a save and the gate agree without a restart. The default
/// registry carries no user policy — the zero-policy state.
pub fn install_user_policy(
    registry: &CapabilityRegistry,
    policy: Option<crate::capability_policy::UserPolicy>,
) {
    let handle = registry.user_policy();
    *handle.write().expect("user policy mutex poisoned") = policy;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityMetadata;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    fn echo_capability() -> RegisteredCapability {
        let metadata = CapabilityMetadata::new("test.echo", "0.1.0", "Returns its input unchanged")
            .requiring(Scope::new("test.echo"));
        RegisteredCapability::new(metadata, |input: Value| async move {
            Ok(json!({ "echoed": input }))
        })
    }

    #[tokio::test]
    async fn register_list_round_trip() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();

        let cards = registry.list().await;
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].name, "test.echo");
        assert_eq!(cards[0].required_scopes, vec![Scope::new("test.echo")]);
    }

    #[tokio::test]
    async fn duplicate_registration_is_rejected() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let err = registry.register(echo_capability()).await.unwrap_err();
        assert_eq!(
            err,
            CoreError::DuplicateCapability {
                name: "test.echo".into()
            }
        );
        assert_eq!(registry.list().await.len(), 1);
    }

    #[tokio::test]
    async fn invoke_round_trip_through_permission_gate() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let user = Principal::new("user");

        // No grant yet: typed denial, capability did not run.
        let err = registry
            .invoke("test.echo", &user, json!({"hi": 1}))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::PermissionDenied {
                capability: "test.echo".into(),
                scope: Scope::new("test.echo"),
            }
        );

        // After the grant, the round trip completes.
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));
        let out = registry
            .invoke("test.echo", &user, json!({"hi": 1}))
            .await
            .unwrap();
        assert_eq!(out, json!({"echoed": {"hi": 1}}));
    }

    #[tokio::test]
    async fn unknown_capability_is_typed() {
        let registry = CapabilityRegistry::new();
        let err = registry
            .invoke("nope", &Principal::new("user"), json!(null))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::UnknownCapability {
                name: "nope".into()
            }
        );
    }

    #[tokio::test]
    async fn handler_failure_is_typed() {
        let registry = CapabilityRegistry::new();
        let metadata = CapabilityMetadata::new("test.boom", "0.1.0", "Always fails");
        registry
            .register(RegisteredCapability::new(metadata, |_input: Value| async {
                Err("disk on fire".to_string())
            }))
            .await
            .unwrap();

        let err = registry
            .invoke("test.boom", &Principal::new("user"), json!(null))
            .await
            .unwrap_err();
        match err {
            CoreError::CapabilityFailed {
                capability,
                message,
            } => {
                assert_eq!(capability, "test.boom");
                assert_eq!(message, "disk on fire");
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn revoked_scope_denies_again() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let (user, scope) = (Principal::new("user"), Scope::new("test.echo"));
        grant_scope(&registry, user.clone(), scope.clone());

        registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();

        registry
            .permissions()
            .write()
            .expect("permission store mutex poisoned")
            .revoke(&user, &scope);
        assert!(matches!(
            registry.invoke("test.echo", &user, json!(null)).await,
            Err(CoreError::PermissionDenied { .. })
        ));
    }

    /// A Pro-locked capability on a free registry: typed TierDenied,
    /// handler never ran (the side-effect counter stayed at zero).
    #[tokio::test]
    async fn pro_locked_capability_denies_on_free_tier() {
        let ran = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&ran);
        let registry = CapabilityRegistry::new();
        let metadata = CapabilityMetadata::new("test.pro", "0.1.0", "Pro-locked echo")
            .requiring_tier(crate::settings::Tier::Pro);
        registry
            .register(RegisteredCapability::new(metadata, move |input: Value| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move { Ok(json!({ "echoed": input })) }
            }))
            .await
            .unwrap();

        let err = registry
            .invoke("test.pro", &Principal::new("user"), json!(null))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::TierDenied {
                capability: "test.pro".into(),
                required: crate::settings::Tier::Pro,
                current: crate::settings::Tier::Free,
            }
        );
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "handler must not run on a tier denial"
        );
    }

    /// Installing a Pro entitlement lifts the gate: same capability,
    /// same registry, invoke completes.
    #[tokio::test]
    async fn pro_entitlement_lifts_the_tier_gate() {
        let registry = CapabilityRegistry::new();
        let metadata = CapabilityMetadata::new("test.pro", "0.1.0", "Pro-locked echo")
            .requiring_tier(crate::settings::Tier::Pro);
        registry
            .register(RegisteredCapability::new(
                metadata,
                |input: Value| async move { Ok(json!({ "echoed": input })) },
            ))
            .await
            .unwrap();

        install_entitlements(
            &registry,
            Entitlements::from_license_state(&crate::license::LicenseState::Pro {
                license_id: "lic-test".into(),
                expires_at: None,
            }),
        );
        let out = registry
            .invoke("test.pro", &Principal::new("user"), json!({"hi": 1}))
            .await
            .unwrap();
        assert_eq!(out, json!({"echoed": {"hi": 1}}));
    }

    /// Tier check is additive to the scope check: scope denial wins when
    /// both would fail; scope granted + tier unmet denies TierDenied;
    /// both satisfied executes.
    #[tokio::test]
    async fn tier_check_is_additive_to_the_scope_check() {
        let registry = CapabilityRegistry::new();
        let metadata = CapabilityMetadata::new("test.both", "0.1.0", "scope- and tier-gated")
            .requiring(Scope::new("test.both"))
            .requiring_tier(crate::settings::Tier::Pro);
        registry
            .register(RegisteredCapability::new(
                metadata,
                |input: Value| async move { Ok(json!({ "echoed": input })) },
            ))
            .await
            .unwrap();
        let user = Principal::new("user");

        // Scope missing (tier also unmet): the scope denial wins — the
        // existing permission contract is unchanged.
        let err = registry
            .invoke("test.both", &user, json!(null))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::PermissionDenied { .. }));

        // Scope granted, tier still unmet: TierDenied.
        grant_scope(&registry, user.clone(), Scope::new("test.both"));
        let err = registry
            .invoke("test.both", &user, json!(null))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::TierDenied { .. }));

        // Both satisfied: executes.
        install_entitlements(
            &registry,
            Entitlements::from_license_state(&crate::license::LicenseState::Pro {
                license_id: "lic-test".into(),
                expires_at: None,
            }),
        );
        registry
            .invoke("test.both", &user, json!(null))
            .await
            .unwrap();
    }

    /// Capabilities without a tier requirement run identically on a
    /// free default registry — the existing behavior is untouched.
    #[tokio::test]
    async fn no_tier_requirement_runs_on_free() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));
        let out = registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();
        assert_eq!(out, json!({"echoed": null}));
    }

    // --- Admin policy (D8.2) ---

    /// An enforced policy built through the payload constructor, the same
    /// path assembly takes after signature verification.
    fn deny_all(capability: &str) -> crate::policy::EnforcedPolicy {
        crate::policy::EnforcedPolicy::from_payload(crate::policy::PolicyPayload {
            policy_id: "policy-test-1".to_string(),
            issued_at: 1_700_000_000,
            expires_at: None,
            rules: vec![crate::policy::PolicyRule {
                capability: capability.to_string(),
                principal: None,
            }],
        })
    }

    fn deny_principal(
        capability: &str,
        principal: &str,
        policy_id: &str,
    ) -> crate::policy::EnforcedPolicy {
        crate::policy::EnforcedPolicy::from_payload(crate::policy::PolicyPayload {
            policy_id: policy_id.to_string(),
            issued_at: 1_700_000_000,
            expires_at: None,
            rules: vec![crate::policy::PolicyRule {
                capability: capability.to_string(),
                principal: Some(principal.to_string()),
            }],
        })
    }

    /// The D8.2 core criterion: a policy deny rule binds at invoke even
    /// when the scope is granted and the tier is satisfied — and the
    /// unmanaged state (no policy) invokes exactly as before.
    #[tokio::test]
    async fn policy_denies_even_when_scope_and_tier_allow() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));
        install_entitlements(
            &registry,
            Entitlements::from_license_state(&crate::license::LicenseState::Pro {
                license_id: "lic-test".into(),
                expires_at: None,
            }),
        );

        // Unmanaged first: the round trip works.
        registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();

        // Install the policy: the same call, same grant, same tier — denied.
        install_policy(&registry, Some(deny_all("test.echo")));
        let err = registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::PolicyDenied {
                capability: "test.echo".into(),
                policy_id: "policy-test-1".into(),
                rule: "'test.echo' for any principal".into(),
            }
        );
    }

    /// The denial names the policy that denied it, and a rule scoped to
    /// another principal does not deny this one.
    #[tokio::test]
    async fn policy_denial_is_scoped_to_its_principal() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let (user, ci) = (Principal::new("user"), Principal::new("ci-runner"));
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));

        install_policy(
            &registry,
            Some(deny_principal("test.echo", "ci-runner", "policy-test-2")),
        );

        let err = registry
            .invoke("test.echo", &ci, json!(null))
            .await
            .unwrap_err();
        match err {
            CoreError::PolicyDenied { policy_id, .. } => {
                assert_eq!(policy_id, "policy-test-2");
            }
            other => panic!("expected PolicyDenied, got {other:?}"),
        }

        // A principal the rule does not name invokes normally.
        registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();
    }

    /// A prefix rule binds the whole capability family it names.
    #[tokio::test]
    async fn policy_prefix_rule_denies_the_family() {
        let registry = CapabilityRegistry::new();
        let metadata = CapabilityMetadata::new("fs.watch", "0.1.0", "Watches folders")
            .requiring(Scope::new("fs.watch"));
        registry
            .register(RegisteredCapability::new(metadata, |_input: Value| async {
                Ok(json!({}))
            }))
            .await
            .unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("fs.watch"));

        install_policy(
            &registry,
            Some(crate::policy::EnforcedPolicy::from_payload(
                crate::policy::PolicyPayload {
                    policy_id: "policy-test-3".to_string(),
                    issued_at: 1_700_000_000,
                    expires_at: None,
                    rules: vec![crate::policy::PolicyRule {
                        capability: "fs.*".to_string(),
                        principal: None,
                    }],
                },
            )),
        );

        let err = registry
            .invoke("fs.watch", &user, json!(null))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::PolicyDenied { .. }));
    }

    /// Uninstalling the policy (assembly re-evaluation: a signed file
    /// replaced or removed) restores the unmanaged behavior — policy
    /// state is swappable, never a one-way gate.
    #[tokio::test]
    async fn policy_uninstall_restores_unmanaged_invoke() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));

        install_policy(&registry, Some(deny_all("test.echo")));
        assert!(registry
            .invoke("test.echo", &user, json!(null))
            .await
            .is_err());

        install_policy(&registry, None);
        registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();
    }

    // --- User capability policy (0.4 D6.2) ---

    fn user_policy(
        capability: &str,
        effect: crate::capability_policy::PolicyEffect,
    ) -> crate::capability_policy::UserPolicy {
        crate::capability_policy::UserPolicy::new(vec![
            crate::capability_policy::CapabilityPolicyEntry {
                capability: capability.to_string(),
                effect,
            },
        ])
    }

    /// The user's deny effect blocks the invocation at the shared gate —
    /// through `invoke` (palette, plan execution, the automation bridge)
    /// and `invoke_streaming` (chat) alike — ahead of the scope check,
    /// with the handler never running.
    #[tokio::test]
    async fn user_policy_deny_blocks_both_invocation_transports() {
        let ran = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&ran);
        let registry = CapabilityRegistry::new();
        let metadata = CapabilityMetadata::new("test.echo", "0.1.0", "Echo")
            .requiring(Scope::new("test.echo"));
        registry
            .register(RegisteredCapability::new(metadata, move |input: Value| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move { Ok(json!({ "echoed": input })) }
            }))
            .await
            .unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));
        install_user_policy(
            &registry,
            Some(user_policy(
                "test.echo",
                crate::capability_policy::PolicyEffect::Deny,
            )),
        );

        let err = registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap_err();
        match err {
            CoreError::CapabilityPolicyDenied {
                capability,
                pattern,
            } => {
                assert_eq!(capability, "test.echo");
                assert_eq!(pattern, "test.echo");
            }
            other => panic!("expected CapabilityPolicyDenied, got {other:?}"),
        }
        // The streaming transport runs the same gate: the denial is a
        // typed error before any stream exists.
        assert!(matches!(
            registry
                .invoke_streaming("test.echo", &user, json!(null))
                .await
                .unwrap_err(),
            CoreError::CapabilityPolicyDenied { .. }
        ));
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "handler must not run on a policy denial"
        );
    }

    /// An ask effect refuses with the typed ask error until the session
    /// approval lands; the approval is session state, and an explicit
    /// policy removal restores the ungated behavior.
    #[tokio::test]
    async fn user_policy_ask_gates_until_session_approval() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));
        install_user_policy(
            &registry,
            Some(user_policy(
                "test.echo",
                crate::capability_policy::PolicyEffect::Ask,
            )),
        );

        // Ask: refused typed, handler never ran.
        assert!(matches!(
            registry
                .invoke("test.echo", &user, json!(null))
                .await
                .unwrap_err(),
            CoreError::CapabilityPolicyAsk { .. }
        ));
        // Approval: the same invocation passes.
        registry.approve_capability_ask("test.echo");
        assert!(registry.ask_approved("test.echo"));
        registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();
        // Policy removed (the editor's deletion): the ungated behavior
        // returns without a restart.
        install_user_policy(&registry, None);
        registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();
    }

    /// The admin policy still speaks first: where both layers deny, the
    /// typed admin denial wins — the two layers compose in authority
    /// order, they do not merge.
    #[tokio::test]
    async fn admin_policy_denial_wins_over_the_user_policy() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));
        install_policy(&registry, Some(deny_all("test.echo")));
        install_user_policy(
            &registry,
            Some(user_policy(
                "test.echo",
                crate::capability_policy::PolicyEffect::Allow,
            )),
        );

        let err = registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::PolicyDenied { .. }),
            "the admin layer decides when it denies, got {err:?}"
        );
    }

    /// An unlisted capability is untouched: allow and a glob that misses
    /// leave the ordinary gates in charge, exactly as before 0.4.
    #[tokio::test]
    async fn user_policy_leaves_unlisted_capabilities_untouched() {
        let registry = CapabilityRegistry::new();
        registry.register(echo_capability()).await.unwrap();
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("test.echo"));
        install_user_policy(
            &registry,
            Some(user_policy(
                "fs.*",
                crate::capability_policy::PolicyEffect::Deny,
            )),
        );

        registry
            .invoke("test.echo", &user, json!(null))
            .await
            .unwrap();
        // Missing scope still denies typed — allow is not a grant.
        let err = registry
            .invoke("test.echo", &Principal::new("stranger"), json!(null))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::PermissionDenied { .. }));
    }
}
