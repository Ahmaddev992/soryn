//! Marketplace revenue split (stage-7 D7.5): the 70/30 creator/platform
//! attribution over recorded purchases, in the same owner-run local
//! tooling as the D7.3 review store.
//!
//! The trust shape is the D7.3/D6.5 pair, restated as two rules:
//!
//! * **The app never sees payment data.** Checkout is external (the
//!   D6.5 Paddle pattern — `soryn-core::checkout`); the only thing the
//!   accounting ever receives is a *purchase record* the owner writes
//!   after the external checkout confirms: an order id, an opaque
//!   checkout reference, and amounts. No card numbers, no buyer
//!   identity, no Paddle API client, no webhook receiver, no telemetry.
//! * **No network touch.** This is a ledger over local JSONL lines —
//!   the same append-only file the review pipeline uses, so a
//!   submission's approval and the revenue it earns are auditable in
//!   one place.
//!
//! # The split
//!
//! The architecture spec's monetization model fixes 70/30
//! creator/platform. Amounts are integers in the currency's smallest
//! unit (minor units — cents), never floats. The remainder rule is
//! deterministic and documented in [`attribute_split`]: the creator's
//! share rounds *down*, the platform takes the remainder, so a ledger
//! line's two shares always sum to exactly the gross — nothing is lost
//! to rounding, and the attribution is reproducible from the gross
//! alone.
//!
//! # The grant path
//!
//! A purchase's purpose is the entitlement it fulfills. That grant
//! flows through the stage-6 model — never a parallel mechanism:
//!
//! 1. the purchase record names the `license_id` it fulfills;
//! 2. the owner issues the D6.3 signed license for that id (owner
//!    tooling signs; the shipped app never signs);
//! 3. the app validates the license offline (`LicenseValidator`),
//!    resolves `Entitlements` (D6.2), and installs them on the
//!    registry;
//! 4. `CapabilityRegistry::invoke` enforces the tier beside the scope
//!    check — the same single choke point as every other check.
//!
//! The tests at the bottom run exactly that chain end to end.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::PluginError;

/// The creator's share of a purchase, in basis points (70.00%). The
/// architecture spec's monetization model; a constant, not a setting —
/// a split that varied per install would be a lie in the books.
pub const CREATOR_SHARE_BPS: u64 = 7_000;

/// The platform's share, in basis points (30.00%). Kept as its own
/// constant so the pair is readable side by side; the split function
/// derives the remainder from [`CREATOR_SHARE_BPS`], so this constant
/// is documentation of the complement (7_000 + 3_000 = 10_000).
pub const PLATFORM_SHARE_BPS: u64 = 3_000;

/// How a purchase's gross amount lands: creator and platform shares in
/// the purchase currency's minor units. The two always sum to the
/// gross — the invariant [`attribute_split`] guarantees and the tests
/// pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitAttribution {
    /// The creator's share, minor units.
    pub creator_minor: u64,
    /// The platform's share, minor units.
    pub platform_minor: u64,
}

/// Split a purchase's gross amount 70/30. Pure, integer-only, exact.
///
/// The remainder rule: the creator's share is the floor of
/// `gross × 70%`; the platform takes what is left. Rounding therefore
/// favors the platform by at most one minor unit — the operator runs
/// the books, so the creator's entitlement is never overstated. The
/// formula avoids overflow for *any* `u64` gross: it splits the amount
/// into whole hundreds and a remainder before scaling, so no
/// intermediate ever exceeds ~10⁴.
///
/// A zero gross is not a purchase (free plugins have no purchase
/// record at all, not a zero one) — typed error, never a silent
/// attribution of nothing.
pub fn attribute_split(gross_minor: u64) -> Result<SplitAttribution, PluginError> {
    if gross_minor == 0 {
        return Err(PluginError::RevenueSplit(
            "purchase gross amount must be positive; free plugins carry no purchase record".into(),
        ));
    }
    let (hundreds, rem) = (gross_minor / 100, gross_minor % 100);
    let creator_minor = hundreds * (CREATOR_SHARE_BPS / 100) + rem * CREATOR_SHARE_BPS / 10_000;
    let platform_minor = gross_minor - creator_minor;
    Ok(SplitAttribution {
        creator_minor,
        platform_minor,
    })
}

/// One purchase, as the owner's accounting receives it from the
/// external checkout — the *minimum* that reconciliation needs, and
/// nothing that belongs to a buyer. Serialized as JSON in the CLI flow
/// (`soryn-plugin-pack purchase`); stored as a flat ledger line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseRecord {
    /// The external checkout's order identifier, opaque here. The one
    /// key back to the payment processor's own records.
    pub purchase_id: String,
    /// The purchased plugin's manifest name — the install identity.
    pub plugin_name: String,
    /// SHA-256 (lowercase hex) of the exact `.sorynplug` bytes the
    /// purchase fulfills — the same content addressing every other
    /// record in the store uses, so a purchase names its submission.
    pub package_sha256: String,
    /// The D6.3 license id this purchase fulfills. The grant path's
    /// join key: the owner issues a license with this id, the app
    /// validates it, the registry enforces the tier.
    pub license_id: String,
    /// Gross amount in the currency's minor units (cents for USD).
    pub gross_minor: u64,
    /// ISO 4217 code, three uppercase letters. Totals never mix
    /// currencies — the summary groups by this.
    pub currency: String,
    /// The external checkout's reference for this transaction, opaque.
    /// Deliberately a string with no structure the app interprets: the
    /// moment code parses payment references it is a payment client.
    pub checkout_reference: String,
    /// Unix seconds the purchase was recorded. The caller injects the
    /// clock (the `InstalledPlugin` rule).
    pub recorded_at_unix: u64,
}

impl PurchaseRecord {
    /// Structural validation, run before the record touches the
    /// ledger. Field presence and shape only — the amounts' split math
    /// lives in [`attribute_split`], the single source of truth.
    pub fn validate(&self) -> Result<(), PluginError> {
        for (field, value) in [
            ("purchase_id", &self.purchase_id),
            ("plugin_name", &self.plugin_name),
            ("license_id", &self.license_id),
        ] {
            if value.trim().is_empty() {
                return Err(PluginError::RevenueSplit(format!(
                    "purchase record field '{field}' must not be empty"
                )));
            }
        }
        validate_package_digest(&self.package_sha256)?;
        validate_currency_code(&self.currency)?;
        if self.checkout_reference.trim().is_empty() {
            return Err(PluginError::RevenueSplit(
                "purchase record field 'checkout_reference' must not be empty".into(),
            ));
        }
        Ok(())
    }
}

/// A lowercase-hex SHA-256 digest — the same shape the catalog pins.
fn validate_package_digest(digest: &str) -> Result<(), PluginError> {
    let valid = digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if valid {
        Ok(())
    } else {
        Err(PluginError::RevenueSplit(
            "purchase record 'package_sha256' must be a lowercase hex SHA-256 digest".into(),
        ))
    }
}

/// An ISO 4217 currency code: exactly three uppercase ASCII letters.
fn validate_currency_code(code: &str) -> Result<(), PluginError> {
    let valid = code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase());
    if valid {
        Ok(())
    } else {
        Err(PluginError::RevenueSplit(
            "purchase record 'currency' must be a three-letter ISO 4217 code (e.g. USD)".into(),
        ))
    }
}

/// Totals over one currency's purchases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CurrencyTotals {
    /// How many purchase records the currency saw.
    pub purchases: u64,
    /// Sum of gross amounts, minor units.
    pub gross_minor: u64,
    /// Sum of creator shares — the payout obligation, minor units.
    pub creator_minor: u64,
    /// Sum of platform shares, minor units.
    pub platform_minor: u64,
}

/// The ledger replay's verdict: per-currency totals. Currencies are
/// never mixed into one number — a mixed total is a wrong total, so
/// the map is the shape, not a flattened sum.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SplitSummary {
    /// Totals keyed by currency code.
    pub by_currency: BTreeMap<String, CurrencyTotals>,
}

impl SplitSummary {
    /// An empty summary.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one recorded attribution into the totals.
    pub fn record(&mut self, currency: &str, attribution: &SplitAttribution) {
        let totals = self.by_currency.entry(currency.to_string()).or_default();
        totals.purchases += 1;
        totals.gross_minor += attribution.creator_minor + attribution.platform_minor;
        totals.creator_minor += attribution.creator_minor;
        totals.platform_minor += attribution.platform_minor;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The split table: exact 70/30 over representative amounts,
    /// including the sub-cent rounding cases.
    #[test]
    fn split_table() {
        let cases: &[(u64, u64, u64)] = &[
            (1, 0, 1), // floor(0.7) = 0 — platform takes the remainder
            (10, 7, 3),
            (100, 70, 30),
            (499, 349, 150),    // $4.99: 349.3 → 349
            (790, 553, 237),    // $7.90
            (7900, 5530, 2370), // $79.00 — the Pro annual default
            (999_999, 699_999, 300_000),
        ];
        for &(gross, creator, platform) in cases {
            let split = attribute_split(gross).expect("positive gross splits");
            assert_eq!(
                split,
                SplitAttribution {
                    creator_minor: creator,
                    platform_minor: platform
                },
                "gross {gross}"
            );
            assert_eq!(
                split.creator_minor + split.platform_minor,
                gross,
                "shares must sum to the gross exactly"
            );
        }
    }

    /// Shares sum to the gross for every amount in a sweep — the
    /// no-lost-cents invariant, including past the point where a naive
    /// `gross * 7000` would overflow a u64.
    #[test]
    fn shares_always_sum_to_gross() {
        for gross in [
            1u64,
            2,
            3,
            99,
            100,
            101,
            9_999,
            123_456_789,
            u64::MAX,
            u64::MAX - 1,
        ] {
            let split = attribute_split(gross).expect("positive gross splits");
            assert_eq!(
                split.creator_minor + split.platform_minor,
                gross,
                "gross {gross}"
            );
        }
    }

    /// The creator's share is exactly floor(gross × 0.7) — a direct
    /// check of the remainder rule, independent of the sum invariant.
    #[test]
    fn creator_share_is_floor_of_seventy_percent() {
        for gross in [1u64, 7, 43, 100, 333, 5_001, 867_5309] {
            let split = attribute_split(gross).unwrap();
            let expected = (gross as u128) * 7 / 10;
            assert_eq!(split.creator_minor as u128, expected, "gross {gross}");
        }
    }

    /// Zero gross is a typed error, not a zero attribution.
    #[test]
    fn zero_gross_is_typed_error() {
        let err = attribute_split(0).unwrap_err();
        assert_eq!(err.kind(), "revenue_split");
        assert!(err.to_string().contains("must be positive"));
    }

    /// Record validation: the happy path and every rejection class.
    #[test]
    fn purchase_record_validation() {
        let record = PurchaseRecord {
            purchase_id: "pdl-ord-1".into(),
            plugin_name: "bulk-rename".into(),
            package_sha256: "a".repeat(64),
            license_id: "lic-1".into(),
            gross_minor: 499,
            currency: "USD".into(),
            checkout_reference: "checkout-ref-1".into(),
            recorded_at_unix: 1_760_000_000,
        };
        record.validate().expect("well-formed record validates");

        // Digest: wrong length, non-hex, uppercase.
        for bad in [
            String::new(),
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            let mut r = record.clone();
            r.package_sha256 = bad.clone();
            let err = r.validate().unwrap_err();
            assert_eq!(err.kind(), "revenue_split", "digest {bad:?}");
        }

        // Currency: lowercase and wrong length refuse — no mixed totals.
        for bad in ["usd", "US", "USDD", "US1", ""] {
            let mut r = record.clone();
            r.currency = bad.to_string();
            assert_eq!(r.validate().unwrap_err().kind(), "revenue_split", "{bad:?}");
        }

        // Identity fields: empty or whitespace-only refuse.
        for field in [
            "purchase_id",
            "plugin_name",
            "license_id",
            "checkout_reference",
        ] {
            let mut r = record.clone();
            match field {
                "purchase_id" => r.purchase_id = "  ".into(),
                "plugin_name" => r.plugin_name = String::new(),
                "license_id" => r.license_id = String::new(),
                "checkout_reference" => r.checkout_reference = String::new(),
                _ => unreachable!(),
            }
            assert_eq!(r.validate().unwrap_err().kind(), "revenue_split", "{field}");
        }
    }

    /// The summary folds per currency and never mixes them.
    #[test]
    fn summary_folds_per_currency() {
        let mut summary = SplitSummary::new();
        summary.record("USD", &attribute_split(499).unwrap() /* 349 / 150 */);
        summary.record(
            "USD",
            &attribute_split(7900).unwrap(), /* 5530 / 2370 */
        );
        summary.record("EUR", &attribute_split(100).unwrap() /* 70 / 30 */);

        assert_eq!(summary.by_currency.len(), 2);
        let usd = summary.by_currency["USD"];
        assert_eq!(usd.purchases, 2);
        assert_eq!(usd.gross_minor, 8399);
        assert_eq!(usd.creator_minor, 5879);
        assert_eq!(usd.platform_minor, 2520);

        let eur = summary.by_currency["EUR"];
        assert_eq!(eur.purchases, 1);
        assert_eq!(eur.gross_minor, 100);
        assert_eq!(eur.creator_minor, 70);
        assert_eq!(eur.platform_minor, 30);
    }

    /// The acceptance chain end to end (D7.5 → D6.3 → D6.2 → registry):
    /// a purchase record names the license it fulfills; the owner-issued
    /// D6.3 license validates offline; the entitlement it resolves lifts
    /// the tier gate at `CapabilityRegistry::invoke` — the same single
    /// choke point as every other check, never a parallel mechanism.
    #[tokio::test]
    async fn purchased_license_grants_pro_through_the_registry_check() {
        use serde_json::{json, Value};
        use soryn_core::capability::{CapabilityMetadata, RegisteredCapability};
        use soryn_core::license::{LicensePayload, LicenseState, LicenseTier, LicenseValidator};
        use soryn_core::permission::Principal;
        use soryn_core::{install_entitlements, CoreError, Entitlements};

        let record = PurchaseRecord {
            purchase_id: "pdl-ord-grant".into(),
            plugin_name: "bulk-rename".into(),
            package_sha256: "d".repeat(64),
            license_id: "lic-purchase-test".into(),
            gross_minor: 7900,
            currency: "USD".into(),
            checkout_reference: "checkout-ref-grant".into(),
            recorded_at_unix: 1_760_000_000,
        };
        record.validate().expect("well-formed purchase record");

        // Owner-side issuance (D6.3): the license the purchase fulfills.
        // Owner tooling signs; the shipped app never does.
        let key = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        let payload = LicensePayload {
            license_id: record.license_id.clone(),
            tier: LicenseTier::Pro,
            issued_at: 1_760_000_000,
            expires_at: None,
            seats: None,
        };
        let license_bytes = serde_json::to_vec(
            &soryn_core::license::sign_payload(&key, &payload)
                .expect("signing a payload cannot fail"),
        )
        .expect("license serializes");

        // The app side: offline validation → entitlement state.
        let pubkey_hex = hex::encode(key.verifying_key().to_bytes());
        let validator = LicenseValidator::from_public_key_hex(&pubkey_hex).expect("key parses");
        let state = validator.evaluate_bytes(&license_bytes, payload.issued_at + 1);
        let license_id = match &state {
            LicenseState::Pro { license_id, .. } | LicenseState::Business { license_id, .. } => {
                license_id.clone()
            }
            LicenseState::Free { reason } => {
                panic!("purchase-fulfilled license must be Pro: {reason:?}")
            }
        };
        assert_eq!(
            license_id, record.license_id,
            "the grant lands on the purchased id"
        );
        let entitlements = Entitlements::from_license_state(&state);

        // The registry gates a purchased plugin's Pro capability.
        let registry = soryn_core::CapabilityRegistry::new();
        let metadata = CapabilityMetadata::new("market.pro.echo", "0.1.0", "purchased capability")
            .requiring_tier(soryn_core::settings::Tier::Pro);
        registry
            .register(RegisteredCapability::new(
                metadata,
                |input: Value| async move { Ok(json!({ "echoed": input })) },
            ))
            .await
            .unwrap();

        // Before the grant: typed tier denial, handler never runs.
        let err = registry
            .invoke("market.pro.echo", &Principal::new("user"), json!(null))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::TierDenied { .. }));

        // After the grant: the purchase-fulfilled license lifts the gate.
        install_entitlements(&registry, entitlements);
        let out = registry
            .invoke("market.pro.echo", &Principal::new("user"), json!({"hi": 1}))
            .await
            .expect("Pro entitlement satisfies the tier check");
        assert_eq!(out, json!({ "echoed": {"hi": 1} }));
    }
}
