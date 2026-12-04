//! Admin-signed policy controls (stage-8 D8.2): a machine-local policy
//! file that denies capability invocations no matter what the permission
//! store or the tier entitlement would allow.
//!
//! The format is the D6.3 license scheme applied to policy: a small JSON
//! document — a payload (policy id, issue time, optional expiry, deny
//! rules) plus an Ed25519 signature over the payload's canonical serde
//! serialization. Validation is entirely offline — file read + signature
//! check + expiry comparison. There is no management plane and no network
//! egress anywhere in this module: the policy file is provisioned by
//! deployment tooling (D8.4) beside the license, and the admin's public
//! key is deploy-time configuration (`SORYN_POLICY_PUBKEY`, hex Ed25519),
//! never embedded or in-repo.
//!
//! Deny-by-default is deliberately *not* the semantics. A policy carries
//! deny rules only; everything it does not name stays governed by the
//! existing permission model and tier check. The policy layer is a
//! restriction the admin adds on top, not a second grant store to keep
//! in sync — and the deny check runs first in `registry.invoke`, so a
//! rule binds even when scopes and tier would both allow the call.
//!
//! The lockout rule holds here too, from both directions: a policy never
//! gates user data (only capability invocation), and an unusable policy —
//! absent, corrupt, forged, expired — is *not installed*, typed, with a
//! logged reason. A tampered policy falls back to no policy (the admin's
//! signature cannot be forged), never to a deny-all file an attacker
//! dropped in place. Every outcome is typed, never a crash.

use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One deny rule: a capability (or capability family) that may not be
/// invoked on this machine, optionally scoped to one principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Capability name the rule denies. An exact name (`fs.watch`) or a
    /// prefix glob with a trailing `*` (`fs.*` — every capability whose
    /// name starts with `fs.`). Scopes are covered transitively: rules
    /// name capabilities because a scope can be required by several
    /// capabilities the admin may want to treat differently.
    pub capability: String,
    /// The principal the rule denies. `None` denies every principal on
    /// this machine — the common case for a machine-wide policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
}

impl PolicyRule {
    /// Human-readable form for the typed denial's message. Crate-visible:
    /// the registry embeds it in `CoreError::PolicyDenied`.
    pub(crate) fn describe(&self) -> String {
        match &self.principal {
            Some(principal) => format!("'{}' for principal '{principal}'", self.capability),
            None => format!("'{}' for any principal", self.capability),
        }
    }

    /// Whether this rule denies invoking `capability` as `principal`.
    fn matches(&self, capability: &str, principal: &crate::permission::Principal) -> bool {
        let capability_matches = match self.capability.strip_suffix('*') {
            Some(prefix) => capability.starts_with(prefix),
            None => capability == self.capability,
        };
        let principal_matches = match &self.principal {
            Some(name) => principal.as_str() == name,
            None => true,
        };
        capability_matches && principal_matches
    }
}

/// The signed payload. Serialized exactly as-is for signing: serde derives
/// give a canonical byte string (fixed field order, no maps), so the bytes
/// a signer signs are the bytes a verifier reconstructs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyPayload {
    /// Opaque identifier for deployment audit. Carries no user identity.
    pub policy_id: String,
    /// Unix time (seconds) the policy was issued.
    pub issued_at: u64,
    /// Unix time (seconds) after which the policy is expired. `None`
    /// means non-expiring. An expired policy is uninstalled (see
    /// [`PolicyState`]) — the machine reverts to the unsigned state its
    /// admin last signed, never to a stale restriction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// The deny rules, evaluated in order; the first match denies.
    pub rules: Vec<PolicyRule>,
}

/// The on-disk document: payload plus detached signature (hex-encoded) —
/// the exact shape [`crate::license::LicenseFile`] uses for licenses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyFile {
    pub payload: PolicyPayload,
    /// Hex-encoded Ed25519 signature over `serde_json::to_vec(&payload)`.
    pub signature: String,
}

/// Strict-path errors for [`PolicyValidator::validate`]. Evaluation
/// (`evaluate`) maps every one of these into an uninstalled policy
/// instead — a policy that cannot verify is never enforced.
#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("policy file could not be read: {0}")]
    Io(#[from] std::io::Error),
    #[error("policy file is malformed: {0}")]
    Malformed(String),
    #[error("policy signature does not verify")]
    BadSignature,
    #[error("policy expired at unix time {expired_at}")]
    Expired { expired_at: u64 },
}

/// Why no policy is enforced. Typed, logged at assembly — the machine's
/// invocation surface is then governed by the permission model alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyInactiveReason {
    /// No policy file at the expected path — the ordinary unmanaged state.
    NoPolicyFile,
    /// No admin public key is configured: policy files are never verified
    /// against an embedded key, so an unkeyed install enforces nothing.
    NoPublicKey,
    /// The file exists but could not be read.
    Unreadable(String),
    /// The file is not valid JSON or not the expected shape.
    Malformed(String),
    /// The signature does not verify against the payload.
    BadSignature,
    /// A validly signed policy whose expiry has passed.
    Expired { expired_at: u64 },
}

/// The enforced state a registry holds, resolved once at assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyState {
    /// A validly signed, unexpired policy is enforced at `invoke`.
    Active(EnforcedPolicy),
    /// No policy is enforced, with the reason.
    Inactive { reason: PolicyInactiveReason },
}

/// The policy a registry enforces: the signed rules, keyed by the policy
/// that carried them so denials name their source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcedPolicy {
    pub policy_id: String,
    rules: Vec<PolicyRule>,
}

impl EnforcedPolicy {
    /// Construct from a verified payload — the assembly path's only
    /// constructor, so an `EnforcedPolicy` in memory always traces to a
    /// signature the admin's key verified.
    pub fn from_payload(payload: PolicyPayload) -> Self {
        Self {
            policy_id: payload.policy_id,
            rules: payload.rules,
        }
    }

    /// The first rule that denies invoking `capability` as `principal`,
    /// if any. Order is the payload's rule order — a policy author can
    /// reason about precedence locally, with no cross-file semantics.
    pub fn denies(
        &self,
        capability: &str,
        principal: &crate::permission::Principal,
    ) -> Option<&PolicyRule> {
        self.rules
            .iter()
            .find(|rule| rule.matches(capability, principal))
    }

    /// The rules as signed (for the tier/admin surface to display).
    pub fn rules(&self) -> &[PolicyRule] {
        &self.rules
    }
}

/// Verifies policy files against the admin's public key — the D6.3
/// validator shape, one key per deployment.
#[derive(Debug, Clone)]
pub struct PolicyValidator {
    key: VerifyingKey,
}

impl PolicyValidator {
    /// A validator for the given Ed25519 public key.
    pub fn new(key: VerifyingKey) -> Self {
        Self { key }
    }

    /// Builds a validator from a hex-encoded 32-byte Ed25519 public key.
    pub fn from_public_key_hex(hex_key: &str) -> Result<Self, PolicyError> {
        let bytes = decode_hex(hex_key)?;
        let key = VerifyingKey::from_bytes(&bytes.try_into().map_err(|_| {
            PolicyError::Malformed("public key must be exactly 32 bytes".to_string())
        })?)
        .map_err(|_| PolicyError::Malformed("invalid Ed25519 public key".to_string()))?;
        Ok(Self { key })
    }

    /// Strict validation: read, parse, verify, check expiry. Returns the
    /// payload on success or a typed error — for call sites and tooling
    /// that must distinguish why a policy did not install.
    pub fn validate<P: AsRef<Path>>(
        &self,
        path: P,
        now_unix: u64,
    ) -> Result<PolicyPayload, PolicyError> {
        let raw = std::fs::read(path)?;
        self.validate_bytes(&raw, now_unix)
    }

    /// Strict validation over in-memory bytes — D8.4's provisioning path
    /// validates policy contents before anything is written to disk.
    pub fn validate_bytes(&self, raw: &[u8], now_unix: u64) -> Result<PolicyPayload, PolicyError> {
        let file: PolicyFile =
            serde_json::from_slice(raw).map_err(|e| PolicyError::Malformed(e.to_string()))?;
        self.verify_payload(&file, now_unix)
    }

    /// Parse, verify, expiry-check — the shared core of the strict paths.
    fn verify_payload(
        &self,
        file: &PolicyFile,
        now_unix: u64,
    ) -> Result<PolicyPayload, PolicyError> {
        let payload_bytes =
            serde_json::to_vec(&file.payload).map_err(|e| PolicyError::Malformed(e.to_string()))?;
        let sig_bytes = decode_hex(&file.signature).map_err(|_| PolicyError::BadSignature)?;
        let sig: [u8; 64] = sig_bytes.try_into().map_err(|_| {
            PolicyError::Malformed("signature must be exactly 64 bytes of hex".to_string())
        })?;
        let sig = Signature::from_slice(&sig).map_err(|_| {
            PolicyError::Malformed("signature is not a valid Ed25519 signature".to_string())
        })?;
        self.key
            .verify(&payload_bytes, &sig)
            .map_err(|_| PolicyError::BadSignature)?;

        if let Some(expires_at) = file.payload.expires_at {
            if now_unix >= expires_at {
                return Err(PolicyError::Expired {
                    expired_at: expires_at,
                });
            }
        }
        Ok(file.payload.clone())
    }
}

/// The assembly path's outcome: evaluate a policy file into the state a
/// registry enforces. Every failure mode is an `Inactive` state — never a
/// panic, never a deny-all fallback (see the module header).
pub fn evaluate<P: AsRef<Path>>(path: P, pubkey_hex: Option<&str>, now_unix: u64) -> PolicyState {
    let Some(hex_key) = pubkey_hex else {
        return PolicyState::Inactive {
            reason: PolicyInactiveReason::NoPublicKey,
        };
    };
    let validator = match PolicyValidator::from_public_key_hex(hex_key) {
        Ok(validator) => validator,
        // A deployed key that does not parse is an administrator's
        // provisioning error; the strict entry points surface it typed
        // and evaluation (used by the shell's best-effort install)
        // proceeds with no policy rather than half of one.
        Err(_) => {
            return PolicyState::Inactive {
                reason: PolicyInactiveReason::NoPublicKey,
            }
        }
    };
    match validator.validate(path, now_unix) {
        Ok(payload) => PolicyState::Active(EnforcedPolicy::from_payload(payload)),
        Err(err) => PolicyState::Inactive {
            reason: match err {
                PolicyError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    PolicyInactiveReason::NoPolicyFile
                }
                PolicyError::Io(e) => PolicyInactiveReason::Unreadable(e.to_string()),
                PolicyError::Malformed(e) => PolicyInactiveReason::Malformed(e),
                PolicyError::BadSignature => PolicyInactiveReason::BadSignature,
                PolicyError::Expired { expired_at } => PolicyInactiveReason::Expired { expired_at },
            },
        },
    }
}

/// Signs a payload with the given Ed25519 signing key, producing the exact
/// document shape [`PolicyValidator`] verifies. Compiled for tests, dev
/// tooling, and D8.4's provisioning fixtures only — the shipped app never
/// signs policies.
pub fn sign_policy(
    signing_key: &ed25519_dalek::SigningKey,
    payload: &PolicyPayload,
) -> Result<PolicyFile, PolicyError> {
    let payload_bytes =
        serde_json::to_vec(payload).map_err(|e| PolicyError::Malformed(e.to_string()))?;
    let sig = signing_key.sign(&payload_bytes);
    Ok(PolicyFile {
        payload: payload.clone(),
        signature: hex::encode(sig.to_bytes()),
    })
}

fn decode_hex(s: &str) -> Result<Vec<u8>, PolicyError> {
    hex::decode(s.trim()).map_err(|e| PolicyError::Malformed(format!("bad hex: {e}")))
}

/// The shell assembly's entry point (D8.2): admin public key
/// (`SORYN_POLICY_PUBKEY`, hex Ed25519), policy path resolution, and the
/// system clock — the D6.3 assembly shape applied to policy. Never an
/// error: an unusable policy uninstalls typed and the reason is logged;
/// the machine is then governed by the permission model alone. Blocking
/// file I/O — call once at startup, never per invoke.
pub fn evaluate_policy_from_env() -> PolicyState {
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let pubkey = std::env::var(crate::config_path::POLICY_PUBKEY_ENV).ok();
    let path = crate::config_path::default_policy_path();
    let state = evaluate(&path, pubkey.as_deref(), now_unix);
    if let PolicyState::Inactive { reason } = &state {
        // The ordinary states (no key, no file) are silence-worthy; a
        // configured-but-unusable policy is a provisioning problem the
        // operator needs to see.
        if matches!(
            reason,
            PolicyInactiveReason::Unreadable(_)
                | PolicyInactiveReason::Malformed(_)
                | PolicyInactiveReason::BadSignature
        ) {
            tracing::warn!(?reason, path = %path.display(), "admin policy not enforced");
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::license::fixtures::dev_signing_key;
    use crate::permission::Principal;

    fn validator() -> PolicyValidator {
        let key = dev_signing_key().verifying_key();
        PolicyValidator::new(key)
    }

    fn payload(rules: Vec<PolicyRule>, expires_at: Option<u64>) -> PolicyPayload {
        PolicyPayload {
            policy_id: "9c2f4a1d-5e6b-4c7a-8d90-1a2b3c4d5e6f".to_string(),
            issued_at: 1_700_000_000,
            expires_at,
            rules,
        }
    }

    fn write_policy(path: &Path, payload: &PolicyPayload, key: &ed25519_dalek::SigningKey) {
        let file = sign_policy(key, payload).expect("signing a payload cannot fail");
        std::fs::write(path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
    }

    #[test]
    fn signed_policy_evaluates_active_with_rules() {
        let dir = std::env::temp_dir().join("soryn-policy-valid");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("policy.json");
        let rules = vec![PolicyRule {
            capability: "chat.respond".to_string(),
            principal: None,
        }];
        let payload = payload(rules, Some(4_102_444_800));
        write_policy(&path, &payload, &dev_signing_key());

        let state = evaluate(
            &path,
            Some(&crate::license::fixtures::dev_pubkey_hex()),
            1_760_000_000,
        );
        let enforced = match state {
            PolicyState::Active(enforced) => enforced,
            other => panic!("expected Active, got {other:?}"),
        };
        assert_eq!(enforced.policy_id, payload.policy_id);
        assert_eq!(
            enforced.denies("chat.respond", &Principal::new("user")),
            Some(&PolicyRule {
                capability: "chat.respond".to_string(),
                principal: None,
            })
        );
        assert!(enforced
            .denies("search.query", &Principal::new("user"))
            .is_none());
    }

    #[test]
    fn no_key_configured_enforces_nothing() {
        let state = evaluate("/nonexistent/soryn/policy.json", None, 1_760_000_000);
        assert_eq!(
            state,
            PolicyState::Inactive {
                reason: PolicyInactiveReason::NoPublicKey
            }
        );
    }

    #[test]
    fn missing_file_is_ordinary_unmanaged_state() {
        let state = evaluate(
            "/nonexistent/soryn/policy.json",
            Some(&crate::license::fixtures::dev_pubkey_hex()),
            1_760_000_000,
        );
        assert_eq!(
            state,
            PolicyState::Inactive {
                reason: PolicyInactiveReason::NoPolicyFile
            }
        );
    }

    #[test]
    fn expired_policy_uninstalls_typed() {
        let dir = std::env::temp_dir().join("soryn-policy-expired");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("policy.json");
        write_policy(
            &path,
            &payload(vec![], Some(1_760_000_000)),
            &dev_signing_key(),
        );

        let state = evaluate(
            &path,
            Some(&crate::license::fixtures::dev_pubkey_hex()),
            1_760_000_001,
        );
        assert_eq!(
            state,
            PolicyState::Inactive {
                reason: PolicyInactiveReason::Expired {
                    expired_at: 1_760_000_000
                }
            }
        );
    }

    #[test]
    fn tampered_payload_fails_signature() {
        let dir = std::env::temp_dir().join("soryn-policy-tampered");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("policy.json");
        write_policy(
            &path,
            &payload(
                vec![PolicyRule {
                    capability: "chat.respond".to_string(),
                    principal: None,
                }],
                Some(4_102_444_800),
            ),
            &dev_signing_key(),
        );

        // Change a payload field without re-signing: the payload no
        // longer matches the signature, and the tampered rule never
        // enforces. (Same shape — the rejection is BadSignature, not
        // Malformed, proving the signature check is what fails.)
        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("1700000000", "1700000001");
        std::fs::write(&path, tampered).unwrap();

        let state = evaluate(
            &path,
            Some(&crate::license::fixtures::dev_pubkey_hex()),
            1_760_000_000,
        );
        assert_eq!(
            state,
            PolicyState::Inactive {
                reason: PolicyInactiveReason::BadSignature
            }
        );
    }

    #[test]
    fn forged_signature_from_wrong_key_fails() {
        // A second, unrelated keypair: a well-formed signature that is not
        // the admin's — rejected, and nothing enforces.
        let impostor = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let dir = std::env::temp_dir().join("soryn-policy-forged");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("policy.json");
        write_policy(&path, &payload(vec![], None), &impostor);

        let state = evaluate(
            &path,
            Some(&crate::license::fixtures::dev_pubkey_hex()),
            1_760_000_000,
        );
        assert_eq!(
            state,
            PolicyState::Inactive {
                reason: PolicyInactiveReason::BadSignature
            }
        );
    }

    #[test]
    fn prefix_glob_matches_family_exact_matches_one() {
        let rule = PolicyRule {
            capability: "fs.*".to_string(),
            principal: None,
        };
        assert!(rule.matches("fs.watch", &Principal::new("user")));
        assert!(rule.matches("fs.query_events", &Principal::new("ci")));
        assert!(!rule.matches("search.query", &Principal::new("user")));

        let exact = PolicyRule {
            capability: "chat.respond".to_string(),
            principal: Some("ci-runner".to_string()),
        };
        assert!(exact.matches("chat.respond", &Principal::new("ci-runner")));
        assert!(!exact.matches("chat.respond", &Principal::new("shell")));
        assert!(!exact.matches("chat.respond", &Principal::new("ci-runner-2")));
        assert!(!exact.matches("search.query", &Principal::new("ci-runner")));
    }

    #[test]
    fn sign_policy_round_trips_through_strict_validation() {
        let payload = payload(
            vec![PolicyRule {
                capability: "automation.run".to_string(),
                principal: Some("service-account".to_string()),
            }],
            None,
        );
        let file = sign_policy(&dev_signing_key(), &payload).unwrap();
        let bytes = serde_json::to_vec(&file).unwrap();
        let verified = validator()
            .validate_bytes(&bytes, payload.issued_at + 1)
            .expect("signed policy verifies");
        assert_eq!(verified, payload);
    }
}
