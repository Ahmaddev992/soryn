//! The capability registry: every component's work is registered here,
//! and nothing executes from a plan that didn't pass the permission model.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::RwLock;
use tracing::instrument;

use crate::capability::{CapabilityMetadata, RegisteredCapability};
use crate::permission::{PermissionStore, Principal, Scope};
use crate::{CoreError, CoreResult};

/// Registry of what SORYN can do: core built-ins now, native kernels and
/// plugins as later stages register themselves. Shared by `Arc` across the
/// orchestrator; the permission store rides along so invoke can gate.
#[derive(Debug, Default)]
pub struct CapabilityRegistry {
    capabilities: RwLock<HashMap<String, RegisteredCapability>>,
    permissions: Arc<std::sync::RwLock<PermissionStore>>,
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

    /// Invoke a capability on behalf of a principal: permission check first,
    /// typed `PermissionDenied` when a required scope is missing, handler
    /// failure as typed `CapabilityFailed` — a capability's error message
    /// never becomes an untyped crash.
    #[instrument(name = "registry.invoke", skip(self, input))]
    pub async fn invoke(
        &self,
        name: &str,
        principal: &Principal,
        input: Value,
    ) -> CoreResult<Value> {
        let (capability, missing) = {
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
            (capability.clone(), missing)
        };

        if let Some(scope) = missing {
            return Err(CoreError::PermissionDenied {
                capability: name.to_string(),
                scope,
            });
        }

        capability
            .invoke(input)
            .await
            .map_err(|message| CoreError::CapabilityFailed {
                capability: name.to_string(),
                message,
            })
    }
}

/// Grant helper used by the shell/automation host: acquire the permission
/// store and record an approved scope for `principal`.
pub fn grant_scope(registry: &CapabilityRegistry, principal: Principal, scope: Scope) {
    let store = registry.permissions();
    let mut permissions = store.write().expect("permission store mutex poisoned");
    permissions.grant(principal, scope);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityMetadata;
    use serde_json::json;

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
}
