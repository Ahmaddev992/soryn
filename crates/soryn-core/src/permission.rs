//! Permission model: scopes, grants, and the in-memory approval store.
//!
//! Stage 0 keeps the grant store in memory; the user-approval flow
//! (request → pending grant → approve/revoke) is already shaped the way
//! the shell will surface it in the plan/execute/result strip.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::CoreResult;

/// A capability requirement, e.g. `fs.read` or `automation.timers`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Scope(String);

impl Scope {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who acts on capabilities: the user, an automation, a plan — an opaque id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Principal(String);

impl Principal {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Principal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A requested grant awaiting the user's decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingGrant {
    pub id: u64,
    pub principal: Principal,
    pub scope: Scope,
}

/// In-memory grant store: approved scopes per principal, plus the pending
/// queue a user approves or rejects. Shared by `Arc` across the registry.
#[derive(Debug, Default)]
pub struct PermissionStore {
    granted: HashMap<Principal, HashSet<Scope>>,
    pending: HashMap<u64, PendingGrant>,
    next_pending_id: u64,
}

impl PermissionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Grant `scope` to `principal` directly (user-approval shortcut).
    pub fn grant(&mut self, principal: Principal, scope: Scope) {
        self.granted.entry(principal).or_default().insert(scope);
    }

    /// Revoke a previously granted scope; revoking an ungranted scope is a no-op.
    pub fn revoke(&mut self, principal: &Principal, scope: &Scope) {
        if let Some(scopes) = self.granted.get_mut(principal) {
            scopes.remove(scope);
        }
    }

    /// True only when the scope was granted (approved) for this principal.
    pub fn is_granted(&self, principal: &Principal, scope: &Scope) -> bool {
        self.granted
            .get(principal)
            .is_some_and(|scopes| scopes.contains(scope))
    }

    /// File a grant request the user must approve before it takes effect.
    pub fn request(&mut self, principal: Principal, scope: Scope) -> PendingGrant {
        let id = self.next_pending_id;
        self.next_pending_id += 1;
        let request = PendingGrant {
            id,
            principal: principal.clone(),
            scope: scope.clone(),
        };
        self.pending.insert(id, request.clone());
        request
    }

    /// User approves a pending request: the grant takes effect.
    pub fn approve(&mut self, request_id: u64) -> CoreResult<PendingGrant> {
        let request = self.pending.remove(&request_id).ok_or_else(|| {
            crate::CoreError::InvalidPlan(format!("no pending grant with id {request_id}"))
        })?;
        self.grant(request.principal.clone(), request.scope.clone());
        Ok(request)
    }

    /// User rejects a pending request: it is dropped without granting.
    pub fn reject(&mut self, request_id: u64) -> CoreResult<PendingGrant> {
        self.pending.remove(&request_id).ok_or_else(|| {
            crate::CoreError::InvalidPlan(format!("no pending grant with id {request_id}"))
        })
    }

    /// The open pending requests for one principal, oldest first —
    /// the prompt dedupe's "is one already filed?" read (D6.3). A
    /// subject's grants all file under the subject's own principal, so
    /// this is the subject's open prompt.
    pub fn pending_for_principal(&self, principal: &Principal) -> Vec<PendingGrant> {
        let mut open: Vec<PendingGrant> = self
            .pending
            .values()
            .filter(|grant| &grant.principal == principal)
            .cloned()
            .collect();
        open.sort_by_key(|grant| grant.id);
        open
    }

    /// Every open pending request, oldest first — the settings
    /// surface's prompt enumeration (D6.3): each open grant is a row
    /// the user can approve or see waiting.
    pub fn pending_all(&self) -> Vec<PendingGrant> {
        let mut open: Vec<PendingGrant> = self.pending.values().cloned().collect();
        open.sort_by_key(|grant| grant.id);
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> Principal {
        Principal::new(name)
    }

    #[test]
    fn grant_then_revoke_round_trip() {
        let mut store = PermissionStore::new();
        let (user, scope) = (p("user"), Scope::new("fs.read"));

        assert!(!store.is_granted(&user, &scope));
        store.grant(user.clone(), scope.clone());
        assert!(store.is_granted(&user, &scope));
        store.revoke(&user, &scope);
        assert!(!store.is_granted(&user, &scope));
    }

    #[test]
    fn grants_are_scoped_per_principal() {
        let mut store = PermissionStore::new();
        let scope = Scope::new("fs.read");
        store.grant(p("alice"), scope.clone());

        assert!(store.is_granted(&p("alice"), &scope));
        assert!(!store.is_granted(&p("bob"), &scope));
    }

    #[test]
    fn pending_grant_approval_flow() {
        let mut store = PermissionStore::new();
        let (user, scope) = (p("user"), Scope::new("automation.timers"));

        let request = store.request(user.clone(), scope.clone());
        // Not granted until approved — denial is the default.
        assert!(!store.is_granted(&user, &scope));

        store.approve(request.id).unwrap();
        assert!(store.is_granted(&user, &scope));
    }

    #[test]
    fn rejected_request_never_grants() {
        let mut store = PermissionStore::new();
        let (user, scope) = (p("user"), Scope::new("fs.write"));

        let request = store.request(user.clone(), scope.clone());
        store.reject(request.id).unwrap();
        assert!(!store.is_granted(&user, &scope));
    }

    #[test]
    fn approving_an_unknown_request_is_an_error() {
        let mut store = PermissionStore::new();
        assert!(store.approve(999).is_err());
        assert!(store.reject(999).is_err());
    }

    #[test]
    fn scope_display_is_the_stored_string() {
        assert_eq!(Scope::new("fs.read").to_string(), "fs.read");
        assert_eq!(Principal::new("user").to_string(), "user");
    }
}
