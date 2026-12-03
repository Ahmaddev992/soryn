//! The entitlement model (stage-6 D6.2): what tier this install can use,
//! resolved from the D6.3 license evaluation, checked at
//! `CapabilityRegistry::invoke` beside the scope check.
//!
//! The resolution rule is unconditional and offline: **a license that
//! validates → Pro; every other outcome → free, with the reason.** There
//! is no env override on this path — `SORYN_TIER` (D6.1) drives the
//! settings store's persisted/display tier only, never enforcement (an
//! environment variable that lifted the gate would be a license bypass).
//! Compile-time cargo features are equally out: one binary serves both
//! tiers, so tier state is runtime data on the registry handle.
//!
//! Like [`crate::license`], nothing here ever blocks access to user data:
//! tier requirements attach to Pro-locked capabilities only, and every
//! failure mode resolves to a typed free state that names why.

use crate::license::{FreeReason, LicenseState, LicenseValidator};

use super::settings::Tier;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The resolved entitlement state a registry enforces. Carries the free
/// reason so the tier surface (D6.4) can show *why* a machine is on free
/// tier without re-reading the license file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntitlementState {
    /// A validly signed, unexpired license was evaluated.
    Pro {
        license_id: String,
        /// Unix seconds the license expires at; `None` is perpetual.
        /// Display-only here (the registry's check is tier-level), but
        /// carried so the tier surface shows expiry without re-reading
        /// the license file.
        expires_at: Option<u64>,
    },
    /// Free tier, with the reason it is not Pro.
    Free { reason: FreeReason },
}

/// The entitlement handle a registry holds: the resolved state plus the
/// tier comparisons `invoke` makes. Shared by `Arc` and swapped as a
/// whole (evaluation happens once at assembly; see the registry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entitlements {
    state: EntitlementState,
}

impl Entitlements {
    /// The zero-config entitlement: free, no license file. What every
    /// registry starts as before assembly evaluates a license.
    pub fn free() -> Self {
        Self {
            state: EntitlementState::Free {
                reason: FreeReason::NoLicenseFile,
            },
        }
    }

    /// Pure resolution: license state in, entitlement out. `Pro` maps to
    /// Pro; every `Free { reason }` maps to free with that reason — the
    /// brief's "license validates → Pro, else free" as a function.
    pub fn from_license_state(state: &LicenseState) -> Self {
        let state = match state {
            LicenseState::Pro {
                license_id,
                expires_at,
            } => EntitlementState::Pro {
                license_id: license_id.clone(),
                expires_at: *expires_at,
            },
            LicenseState::Free { reason } => EntitlementState::Free {
                reason: reason.clone(),
            },
        };
        Self { state }
    }
}

/// Default entitlements are free: a registry built without a license
/// evaluation enforces the free tier (the zero-config install).
impl Default for Entitlements {
    fn default() -> Self {
        Self::free()
    }
}

impl Entitlements {
    /// The tier this entitlement grants.
    pub fn tier(&self) -> Tier {
        match &self.state {
            EntitlementState::Pro { .. } => Tier::Pro,
            EntitlementState::Free { .. } => Tier::Free,
        }
    }

    /// Whether an entitlement satisfies a capability's tier requirement.
    /// Pure so the boundary is table-testable: only a Pro requirement on
    /// a free entitlement denies — free-tier requirements (and no
    /// requirement at all) pass on every tier.
    pub fn satisfies(&self, required: Option<Tier>) -> bool {
        match required {
            None => true,
            Some(Tier::Free) => true,
            Some(Tier::Pro) => self.tier() == Tier::Pro,
        }
    }

    /// The free reason, when this is a free entitlement. For the tier
    /// surface's degraded-state display.
    pub fn free_reason(&self) -> Option<&FreeReason> {
        match &self.state {
            EntitlementState::Free { reason } => Some(reason),
            EntitlementState::Pro { .. } => None,
        }
    }

    /// The resolved state, for the tier surface (D6.4) to project. A
    /// read, not a decision: the registry's `invoke` check stays the
    /// only enforcement point.
    pub fn state_ref(&self) -> &EntitlementState {
        &self.state
    }

    /// The license expiry, when this is a Pro entitlement. Display-only
    /// (the tier check is tier-level); the panel shows it so a paying
    /// user can see when their license renews.
    pub fn pro_expires_at(&self) -> Option<u64> {
        match &self.state {
            EntitlementState::Pro { expires_at, .. } => *expires_at,
            EntitlementState::Free { .. } => None,
        }
    }
}

/// Assembly-time evaluation (D6.2): resolve an install's entitlements
/// from deploy-time key material and the license file, once at startup.
/// The public key is deployment configuration, never embedded — with no
/// key configured no license can be verified, so the install is free
/// (the zero-config state). A *configured* key that does not parse is a
/// deployment error, surfaced typed rather than silently degraded — a
/// paying customer silently on free is worse than a loud startup
/// failure (the D5.4 config precedent).
pub fn evaluate_install(
    pubkey_hex: Option<&str>,
    license_path: &Path,
    now_unix: u64,
) -> Result<Entitlements, crate::license::LicenseError> {
    let Some(hex_key) = pubkey_hex else {
        return Ok(Entitlements::free());
    };
    let validator = LicenseValidator::from_public_key_hex(hex_key)?;
    Ok(Entitlements::from_license_state(
        &validator.evaluate(license_path, now_unix),
    ))
}

/// The shell assembly's entry point: deploy-time public key
/// (`SORYN_LICENSE_PUBKEY`, hex Ed25519), license path resolution, and
/// the system clock. Blocking file I/O — call once at startup, never
/// per invoke.
pub fn evaluate_install_from_env() -> Result<Entitlements, crate::license::LicenseError> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let pubkey = std::env::var(crate::config_path::LICENSE_PUBKEY_ENV).ok();
    evaluate_install(
        pubkey.as_deref(),
        &crate::config_path::default_license_path(),
        now_unix,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_is_the_zero_config_default() {
        let e = Entitlements::free();
        assert_eq!(e.tier(), Tier::Free);
        assert_eq!(e.free_reason(), Some(&FreeReason::NoLicenseFile));
        assert!(!e.satisfies(Some(Tier::Pro)));
    }

    #[test]
    fn pro_license_state_resolves_pro() {
        let e = Entitlements::from_license_state(&LicenseState::Pro {
            license_id: "lic-1".to_string(),
            expires_at: None,
        });
        assert_eq!(e.tier(), Tier::Pro);
        assert!(e.satisfies(Some(Tier::Pro)));
        assert!(e.free_reason().is_none());
    }

    /// Every free reason maps through with its reason attached — the
    /// graceful-reversion rule keeps its explanation at the registry.
    #[test]
    fn every_free_reason_resolves_free_with_reason() {
        let reasons = vec![
            FreeReason::NoLicenseFile,
            FreeReason::Unreadable("locked".to_string()),
            FreeReason::Malformed("bad json".to_string()),
            FreeReason::BadSignature,
            FreeReason::Expired {
                expired_at: 1_760_000_000,
            },
        ];
        for reason in reasons {
            let e = Entitlements::from_license_state(&LicenseState::Free {
                reason: reason.clone(),
            });
            assert_eq!(e.tier(), Tier::Free, "{reason:?}");
            assert_eq!(e.free_reason(), Some(&reason), "{reason:?}");
            assert!(!e.satisfies(Some(Tier::Pro)), "{reason:?}");
            // Free-tier requirements pass on a free entitlement.
            assert!(e.satisfies(Some(Tier::Free)), "{reason:?}");
            assert!(e.satisfies(None), "{reason:?}");
        }
    }

    #[test]
    fn pro_entitlement_passes_every_requirement() {
        let e = Entitlements::from_license_state(&LicenseState::Pro {
            license_id: "lic-1".to_string(),
            expires_at: None,
        });
        assert!(e.satisfies(None));
        assert!(e.satisfies(Some(Tier::Free)));
        assert!(e.satisfies(Some(Tier::Pro)));
    }

    #[test]
    fn satisfaction_table() {
        let free = Entitlements::free();
        let pro = Entitlements::from_license_state(&LicenseState::Pro {
            license_id: "lic-1".to_string(),
            expires_at: None,
        });
        // (entitlement, requirement) → allowed. Only one cell denies:
        // Pro-locked capability on a free entitlement.
        assert!(!free.satisfies(Some(Tier::Pro)));
        assert!(free.satisfies(Some(Tier::Free)));
        assert!(free.satisfies(None));
        assert!(pro.satisfies(Some(Tier::Pro)));
        assert!(pro.satisfies(Some(Tier::Free)));
        assert!(pro.satisfies(None));
    }

    /// The brief's rule end to end: a signed license file + its public
    /// key resolves Pro; a missing file resolves free. Uses the D6.3 dev
    /// keypair (CI fixture) and a temp license written with it.
    #[test]
    fn assembly_resolves_pro_for_signed_license_and_free_for_absent() {
        let dir = std::env::temp_dir().join("soryn-entitlement-assembly");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");

        // No key configured: free regardless of file state.
        let no_key = evaluate_install(None, &path, 1_760_000_000)
            .expect("no-key install is free, not an error");
        assert_eq!(no_key.tier(), Tier::Free);

        let (payload, file_bytes) = crate::license::fixtures::signed_pro_license();
        std::fs::write(&path, file_bytes).unwrap();
        let pro = evaluate_install(
            Some(crate::license::fixtures::dev_pubkey_hex().as_str()),
            &path,
            payload.issued_at + 1,
        )
        .expect("valid key parses");
        assert_eq!(pro.tier(), Tier::Pro);

        // Absent file with a configured key: free with its reason.
        let absent = evaluate_install(
            Some(crate::license::fixtures::dev_pubkey_hex().as_str()),
            &dir.join("nope.json"),
            1_760_000_000,
        )
        .expect("absent file is free, not an error");
        assert_eq!(absent.free_reason(), Some(&FreeReason::NoLicenseFile));
    }

    /// A configured key that does not parse is a deployment error, not a
    /// silent degradation.
    #[test]
    fn malformed_deployed_pubkey_is_a_typed_error() {
        let dir = std::env::temp_dir().join("soryn-entitlement-badkey");
        std::fs::create_dir_all(&dir).unwrap();
        let err = evaluate_install(Some("zz"), &dir.join("license.json"), 0).unwrap_err();
        assert!(matches!(err, crate::license::LicenseError::Malformed(_)));
    }
}
