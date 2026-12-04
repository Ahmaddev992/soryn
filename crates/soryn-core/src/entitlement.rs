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
    /// A validly signed, unexpired Pro license was evaluated.
    Pro {
        license_id: String,
        /// Unix seconds the license expires at; `None` is perpetual.
        /// Display-only here (the registry's check is tier-level), but
        /// carried so the tier surface shows expiry without re-reading
        /// the license file.
        expires_at: Option<u64>,
    },
    /// A validly signed, unexpired Business license (D8.1), activated on
    /// a seat within its pool. Grants everything Pro does — the tier
    /// check reads it as Pro — while carrying the seat identity for the
    /// tier surface ("seat k of n") and the deploy tooling.
    Business {
        license_id: String,
        expires_at: Option<u64>,
        /// Total seats the license covers (≥ 1, signature-verified).
        seats: u32,
        /// The 1-based seat this machine activated.
        seat: u32,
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
    /// Pro; `Business` maps to Business (tier-wise a Pro superset); every
    /// `Free { reason }` maps to free with that reason — the brief's
    /// "license validates → paid, else free" as a function.
    pub fn from_license_state(state: &LicenseState) -> Self {
        let state = match state {
            LicenseState::Pro {
                license_id,
                expires_at,
            } => EntitlementState::Pro {
                license_id: license_id.clone(),
                expires_at: *expires_at,
            },
            LicenseState::Business {
                license_id,
                expires_at,
                seats,
                seat,
            } => EntitlementState::Business {
                license_id: license_id.clone(),
                expires_at: *expires_at,
                seats: *seats,
                seat: *seat,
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
    /// The tier this entitlement grants. Business grants Pro: the tier
    /// vocabulary (`settings::Tier`) stays two-valued — capability
    /// metadata never needs a third value, and a Business seat unlocks
    /// every Pro-locked capability.
    pub fn tier(&self) -> Tier {
        match &self.state {
            EntitlementState::Pro { .. } | EntitlementState::Business { .. } => Tier::Pro,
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
            EntitlementState::Pro { .. } | EntitlementState::Business { .. } => None,
        }
    }

    /// The resolved state, for the tier surface (D6.4) to project. A
    /// read, not a decision: the registry's `invoke` check stays the
    /// only enforcement point.
    pub fn state_ref(&self) -> &EntitlementState {
        &self.state
    }

    /// The license expiry, when this is a paid (Pro or Business)
    /// entitlement. Display-only (the tier check is tier-level); the
    /// panel shows it so a paying user can see when their license
    /// renews.
    pub fn pro_expires_at(&self) -> Option<u64> {
        match &self.state {
            EntitlementState::Pro { expires_at, .. }
            | EntitlementState::Business { expires_at, .. } => *expires_at,
            EntitlementState::Free { .. } => None,
        }
    }

    /// The activated seat and pool size, when this is a Business
    /// entitlement (D8.1) — `(seat, seats)`, seat 1-based. Display and
    /// deployment-tooling identity; the registry's check stays tier-level.
    pub fn business_seat(&self) -> Option<(u32, u32)> {
        match &self.state {
            EntitlementState::Business { seat, seats, .. } => Some((*seat, *seats)),
            _ => None,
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
    evaluate_install_with_seat(pubkey_hex, None, license_path, now_unix)
}

/// [`evaluate_install`] with a seat activation (D8.1): a Business
/// license claimed on a seat within its pool resolves a Business
/// entitlement; a seat outside the pool (over-seat activation) or no
/// seat at all degrades to free, typed. Seat is `None` on ordinary
/// (Pro) deployments.
pub fn evaluate_install_with_seat(
    pubkey_hex: Option<&str>,
    seat: Option<u32>,
    license_path: &Path,
    now_unix: u64,
) -> Result<Entitlements, crate::license::LicenseError> {
    let Some(hex_key) = pubkey_hex else {
        return Ok(Entitlements::free());
    };
    let validator = LicenseValidator::from_public_key_hex(hex_key)?;
    Ok(Entitlements::from_license_state(
        &validator.evaluate_with_seat(license_path, seat, now_unix),
    ))
}

/// The shell assembly's entry point: deploy-time public key
/// (`SORYN_LICENSE_PUBKEY`, hex Ed25519), optional Business seat
/// activation (`SORYN_LICENSE_SEAT`, 1-based, D8.1), license path
/// resolution, and the system clock. Blocking file I/O — call once at
/// startup, never per invoke. An unparsable seat value is ignored with
/// a warning, the `SORYN_TIER` typo convention: deployment tooling
/// (D8.4) provisions it, and a stray value should not take the install
/// below the tier its license file supports unactivated.
pub fn evaluate_install_from_env() -> Result<Entitlements, crate::license::LicenseError> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let pubkey = std::env::var(crate::config_path::LICENSE_PUBKEY_ENV).ok();
    let seat = std::env::var(crate::config_path::LICENSE_SEAT_ENV)
        .ok()
        .and_then(|raw| match raw.trim().parse::<u32>() {
            Ok(seat) => Some(seat),
            Err(_) => {
                tracing::warn!(
                    value = %raw,
                    env = crate::config_path::LICENSE_SEAT_ENV,
                    "ignoring unparsable seat activation"
                );
                None
            }
        });
    evaluate_install_with_seat(
        pubkey.as_deref(),
        seat,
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

    // --- Business seats (D8.1) ---

    #[test]
    fn business_entitlement_grants_pro_tier_with_seat_identity() {
        let e = Entitlements::from_license_state(&LicenseState::Business {
            license_id: "biz-1".to_string(),
            expires_at: Some(1_900_000_000),
            seats: 5,
            seat: 2,
        });
        // Tier-wise Business is a Pro superset: the registry's tier check
        // needs no third tier value.
        assert_eq!(e.tier(), Tier::Pro);
        assert!(e.satisfies(Some(Tier::Pro)));
        assert!(e.satisfies(Some(Tier::Free)));
        assert!(e.satisfies(None));
        assert!(e.free_reason().is_none());
        assert_eq!(e.business_seat(), Some((2, 5)));
        assert_eq!(e.pro_expires_at(), Some(1_900_000_000));
    }

    /// End to end with the dev keypair: a signed N-seat Business file
    /// verifies offline and activates on a seat inside its pool.
    #[test]
    fn per_seat_license_verifies_offline_and_activates_in_pool() {
        let dir = std::env::temp_dir().join("soryn-entitlement-business");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        let (payload, bytes) = crate::license::fixtures::signed_business_license(10);
        std::fs::write(&path, bytes).unwrap();

        let e = evaluate_install_with_seat(
            Some(crate::license::fixtures::dev_pubkey_hex().as_str()),
            Some(7),
            &path,
            payload.issued_at + 1,
        )
        .expect("valid key parses");
        assert_eq!(e.tier(), Tier::Pro, "Business activates the Pro tier");
        assert_eq!(e.business_seat(), Some((7, 10)));
    }

    #[test]
    fn over_seat_activation_degrades_free_typed() {
        let dir = std::env::temp_dir().join("soryn-entitlement-overseat");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        let (_, bytes) = crate::license::fixtures::signed_business_license(3);
        std::fs::write(&path, bytes).unwrap();
        let key = crate::license::fixtures::dev_pubkey_hex();

        // One past the pool and seat zero: typed free, data access
        // unchanged — never a crash, never a lockout.
        for seat in [0u32, 4, u32::MAX] {
            let e =
                evaluate_install_with_seat(Some(key.as_str()), Some(seat), &path, 1_760_000_000)
                    .expect("valid key parses");
            assert_eq!(
                e.free_reason(),
                Some(&FreeReason::SeatOutOfRange { seat, seats: 3 }),
                "seat {seat}"
            );
            assert_eq!(e.tier(), Tier::Free, "seat {seat}");
            assert_eq!(e.business_seat(), None);
        }
    }

    #[test]
    fn unactivated_business_license_degrades_free_typed() {
        let dir = std::env::temp_dir().join("soryn-entitlement-unactivated");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        let (_, bytes) = crate::license::fixtures::signed_business_license(3);
        std::fs::write(&path, bytes).unwrap();

        // No seat claimed: the signed pool is real but nothing is active.
        let e = evaluate_install(
            Some(crate::license::fixtures::dev_pubkey_hex().as_str()),
            &path,
            1_760_000_000,
        )
        .expect("valid key parses");
        assert_eq!(e.free_reason(), Some(&FreeReason::SeatNotActivated));
        assert_eq!(e.tier(), Tier::Free);
    }

    #[test]
    fn expired_business_license_degrades_free_typed() {
        let dir = std::env::temp_dir().join("soryn-entitlement-business-expired");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        let payload = crate::license::LicensePayload {
            license_id: "biz-exp".to_string(),
            tier: crate::license::LicenseTier::Business,
            issued_at: 1_700_000_000,
            expires_at: Some(1_760_000_000),
            seats: Some(3),
        };
        let file =
            crate::license::sign_payload(&crate::license::fixtures::dev_signing_key(), &payload)
                .expect("signing a payload cannot fail");
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

        let e = evaluate_install_with_seat(
            Some(crate::license::fixtures::dev_pubkey_hex().as_str()),
            Some(1),
            &path,
            1_760_000_001,
        )
        .expect("valid key parses");
        assert_eq!(
            e.free_reason(),
            Some(&FreeReason::Expired {
                expired_at: 1_760_000_000
            })
        );
        assert_eq!(e.tier(), Tier::Free);
    }

    /// A stage-6 Pro license under the seat-aware assembly: unchanged —
    /// the seat (present only because a uniform deploy path passes it)
    /// is ignored and the entitlement is Pro.
    #[test]
    fn pro_license_under_seat_aware_assembly_is_unchanged() {
        let dir = std::env::temp_dir().join("soryn-entitlement-pro-seat");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        let (payload, bytes) = crate::license::fixtures::signed_pro_license();
        std::fs::write(&path, bytes).unwrap();

        let e = evaluate_install_with_seat(
            Some(crate::license::fixtures::dev_pubkey_hex().as_str()),
            Some(1),
            &path,
            payload.issued_at + 1,
        )
        .expect("valid key parses");
        assert_eq!(e.tier(), Tier::Pro);
        assert_eq!(e.business_seat(), None, "Pro carries no seat identity");
    }
}
