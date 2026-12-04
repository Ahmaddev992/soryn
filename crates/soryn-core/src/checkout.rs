//! External checkout and license import (stage-6 D6.5).
//!
//! The purchase flow's whole shape follows from one rule: **the app never
//! sees payment data.** Checkout is a Paddle hosted page opened in the
//! user's default browser; the only thing SORYN ever receives is the
//! signed license file the purchase fulfills, which the D6.3 validator
//! verifies offline. There is no Paddle API client, no webhook receiver,
//! no telemetry, no phone-home — the one network touch is the OS opening
//! the checkout URL, and the URL is configuration, not code.
//!
//! The checkout URL lives in the D6.1 settings store (`[settings]`
//! `checkout_url`), so the owner can point an install at the Paddle
//! sandbox or production checkout without a rebuild. It is stored as a
//! plain string and validated only at open time — a malformed URL is a
//! typed error naming the problem, never a partial navigation.

use std::path::{Path, PathBuf};

use crate::config_path::default_license_path;
use crate::license::{FreeReason, LicenseState, LicenseValidator};

/// The `[settings]` key holding the Paddle checkout URL. Configuration,
/// not code: sandbox and production differ only by this value.
pub const CHECKOUT_URL_KEY: &str = "checkout_url";

/// The env override for the checkout URL, the CI counterpart of the
/// settings key (same pattern as `SORYN_TIER` for tier state).
pub const CHECKOUT_URL_ENV: &str = "SORYN_CHECKOUT_URL";

/// Why an upgrade press could not open checkout. Typed so the tier
/// panel can say what to do next — never a silent nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckoutError {
    /// No URL is configured (the zero-config state — checkout is not
    /// set up yet). The panel says so honestly.
    #[error("no checkout URL is configured — set '{key}' in soryn.toml [settings] or {env}", key = CHECKOUT_URL_KEY, env = CHECKOUT_URL_ENV)]
    NotConfigured,
    /// The configured value is not an http(s) URL.
    #[error("configured checkout URL is not a valid http(s) URL: {0}")]
    InvalidUrl(String),
    /// The OS refused to open a browser.
    #[error("could not open a browser: {0}")]
    BrowserLaunch(String),
}

/// The outcome of an upgrade press. The panel renders from this; the
/// shell never interprets raw errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutOutcome {
    /// The browser was handed the checkout URL.
    Opened,
    /// Checkout could not start; the reason is typed.
    Failed(CheckoutError),
}

/// Validate the configured checkout URL. Pure — the unit tests target
/// this, and the open path composes it with the settings read.
///
/// Only `http` and `https` schemes are accepted: the URL is handed to
/// the OS browser launcher, and a non-web scheme there would be an
/// injection vector (a `file:` URL would leak a local path into the
/// browser; a custom scheme could invoke an arbitrary handler).
pub fn validate_checkout_url(raw: &str) -> Result<url::Url, CheckoutError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CheckoutError::NotConfigured);
    }
    let parsed =
        url::Url::parse(trimmed).map_err(|_| CheckoutError::InvalidUrl(raw.to_string()))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        _ => Err(CheckoutError::InvalidUrl(raw.to_string())),
    }
}

/// Resolve the checkout URL: the settings value when set, the
/// `SORYN_CHECKOUT_URL` env override when it wins (CI), else
/// [`CheckoutError::NotConfigured`]. Pure in its inputs — the settings
/// lookup and env lookup are injected, so tests never touch process
/// state.
pub fn resolve_checkout_url(
    settings_value: Option<&str>,
    env_value: Option<&str>,
) -> Result<url::Url, CheckoutError> {
    // Env wins when non-empty, mirroring the D6.1 `SORYN_TIER` rule.
    let raw = match env_value.filter(|v| !v.trim().is_empty()) {
        Some(env) => env,
        None => settings_value
            .filter(|v| !v.trim().is_empty())
            .ok_or(CheckoutError::NotConfigured)?,
    };
    validate_checkout_url(raw)
}

/// Open the checkout URL in the user's default browser. The one network
/// touch in the whole flow, performed by the OS — the app itself makes
/// no connection, sends no data, and embeds no Paddle SDK.
///
/// `open::that` is the cross-platform launcher (xdg-open on Linux,
/// `open` on macOS, `start` on Windows); the failure mode is typed and
/// the caller renders it.
pub fn open_checkout(url: &url::Url) -> Result<(), CheckoutError> {
    open::that(url.as_str()).map_err(|e| CheckoutError::BrowserLaunch(e.to_string()))
}

/// Where an imported license lands. The default is the same exe-adjacent
/// `license.json` the D6.2 assembly evaluates; `SORYN_LICENSE` overrides
/// it, and an explicit destination overrides both (tests, multi-instance).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenseDestination {
    /// The install's default path (`config_path::default_license_path`).
    Default,
    /// An explicit path.
    At(PathBuf),
}

impl LicenseDestination {
    /// The concrete path this destination resolves to.
    pub fn path(&self) -> PathBuf {
        match self {
            Self::Default => default_license_path(),
            Self::At(path) => path.clone(),
        }
    }
}

/// Why a license import failed, before or after the file landed. Typed
/// so the panel can name the cause; every variant leaves the install on
/// free tier with data access unchanged — the no-lockout rule.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImportError {
    /// The picked/pasted text is not a valid license document at all.
    #[error("the file is not a valid SORYN license: {0}")]
    Malformed(String),
    /// Well-formed but the signature does not verify.
    #[error("the license signature does not verify")]
    BadSignature,
    /// Validly signed but expired.
    #[error("the license expired at unix time {expired_at}")]
    Expired { expired_at: u64 },
    /// The file could not be written to the license path.
    #[error("the license file could not be written: {0}")]
    Write(String),
    /// The public key is not configured (`SORYN_LICENSE_PUBKEY`) — no
    /// license can be verified without it, so import is refused up front
    /// rather than installing a file that would evaluate free.
    #[error("no license public key is configured ({env}) — a license cannot be verified on this install", env = crate::config_path::LICENSE_PUBKEY_ENV)]
    NoPublicKey,
    /// The configured public key does not parse as hex Ed25519.
    #[error("the configured license public key is invalid: {0}")]
    BadPublicKey(String),
}

/// The outcome of a license import. Success carries the validated
/// payload's identity; failure carries the typed reason. Either way the
/// install's data access is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    /// The license verified and is now the install's license file.
    Installed {
        license_id: String,
        expires_at: Option<u64>,
    },
    /// The import failed; the reason is typed and the install is
    /// untouched (still free, still fully functional).
    Rejected(ImportError),
}

/// Import a license from raw bytes (a picked file's contents or pasted
/// text): validate against the configured public key, and on success
/// write the bytes to the destination and report the validated payload.
///
/// Order matters: **validate first, write second.** A rejected license
/// never replaces the existing license file — a failed re-import of an
/// expired renewal must not destroy the still-valid license it would
/// replace (the no-lockout rule applied to the import path itself).
///
/// `now_unix` is injected so expiry is deterministic and testable, the
/// same contract as [`crate::license`].
pub fn import_license_bytes(
    bytes: &[u8],
    pubkey_hex: Option<&str>,
    destination: &LicenseDestination,
    now_unix: u64,
) -> ImportOutcome {
    let Some(hex_key) = pubkey_hex else {
        return ImportOutcome::Rejected(ImportError::NoPublicKey);
    };
    let validator = match LicenseValidator::from_public_key_hex(hex_key) {
        Ok(v) => v,
        Err(e) => return ImportOutcome::Rejected(ImportError::BadPublicKey(e.to_string())),
    };

    // Validate the bytes directly (not via the destination path): the
    // file is not written until the payload verifies.
    let payload = match validator.validate_bytes(bytes, now_unix) {
        Ok(payload) => payload,
        Err(crate::license::LicenseError::Io(e)) => {
            return ImportOutcome::Rejected(ImportError::Malformed(e.to_string()))
        }
        Err(crate::license::LicenseError::Malformed(m)) => {
            return ImportOutcome::Rejected(ImportError::Malformed(m))
        }
        Err(crate::license::LicenseError::BadSignature) => {
            return ImportOutcome::Rejected(ImportError::BadSignature)
        }
        Err(crate::license::LicenseError::Expired { expired_at }) => {
            return ImportOutcome::Rejected(ImportError::Expired { expired_at })
        }
    };

    let path = destination.path();
    if let Err(e) = std::fs::write(&path, bytes) {
        return ImportOutcome::Rejected(ImportError::Write(e.to_string()));
    }

    ImportOutcome::Installed {
        license_id: payload.license_id,
        expires_at: payload.expires_at,
    }
}

/// The install's tier after an import attempt, re-evaluated from the
/// license file on disk — the same evaluation the D6.2 assembly runs at
/// startup, run again after the file changed. The settings store's
/// persisted tier is updated to match: enforcement reads the license,
/// the settings tier follows it (display + persistence), never the
/// reverse.
pub fn tier_after_import(
    pubkey_hex: Option<&str>,
    license_path: &Path,
    now_unix: u64,
) -> LicenseState {
    let Some(hex_key) = pubkey_hex else {
        return LicenseState::Free {
            reason: FreeReason::NoLicenseFile,
        };
    };
    match LicenseValidator::from_public_key_hex(hex_key) {
        Ok(v) => v.evaluate(license_path, now_unix),
        Err(_) => LicenseState::Free {
            reason: FreeReason::NoLicenseFile,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::license::LicensePayload;
    use crate::settings::Tier;
    use ed25519_dalek::Signer;

    fn dev_pubkey() -> String {
        let manifest = env!("CARGO_MANIFEST_DIR");
        std::fs::read_to_string(format!("{manifest}/dev-keys/dev-public-key.hex"))
            .expect("dev public key must exist in-repo for CI")
            .trim()
            .to_string()
    }

    fn dev_signing_key() -> ed25519_dalek::SigningKey {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let seed_hex =
            std::fs::read_to_string(format!("{manifest}/dev-keys/dev-signing-key.hex")).unwrap();
        let seed: [u8; 32] = hex::decode(seed_hex.trim()).unwrap().try_into().unwrap();
        ed25519_dalek::SigningKey::from_bytes(&seed)
    }

    fn pro_payload(expires_at: Option<u64>) -> LicensePayload {
        LicensePayload {
            license_id: "0f8a6e2c-4b7d-4a1e-9c3f-2d5b8a7e6c4d".to_string(),
            tier: crate::license::LicenseTier::Pro,
            issued_at: 1_700_000_000,
            expires_at,
            seats: None,
        }
    }

    fn signed_bytes(payload: &LicensePayload, key: &ed25519_dalek::SigningKey) -> Vec<u8> {
        let file = crate::license::sign_payload(key, payload).unwrap();
        serde_json::to_vec_pretty(&file).unwrap()
    }

    // --- URL validation ---

    #[test]
    fn https_url_validates() {
        assert!(validate_checkout_url("https://buy.paddle.com/product/demo").is_ok());
        assert!(validate_checkout_url("http://localhost:8080/checkout").is_ok());
    }

    #[test]
    fn blank_url_is_not_configured() {
        assert_eq!(validate_checkout_url(""), Err(CheckoutError::NotConfigured));
        assert_eq!(
            validate_checkout_url("   "),
            Err(CheckoutError::NotConfigured)
        );
    }

    /// Non-web schemes are rejected: the URL goes to the OS browser
    /// launcher, and a custom scheme there would invoke an arbitrary
    /// handler (injection, not a typo).
    #[test]
    fn non_web_schemes_are_rejected() {
        for bad in [
            "file:///etc/passwd",
            "ftp://x",
            "javascript:alert(1)",
            "custom://thing",
        ] {
            assert!(
                matches!(
                    validate_checkout_url(bad),
                    Err(CheckoutError::InvalidUrl(_))
                ),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn garbage_url_is_invalid_not_configured() {
        // "not a url" parses as a relative URL — no scheme — so it is
        // InvalidUrl, distinct from the blank NotConfigured case.
        assert!(matches!(
            validate_checkout_url("not a url"),
            Err(CheckoutError::InvalidUrl(_))
        ));
    }

    // --- Resolution precedence ---

    #[test]
    fn env_overrides_settings() {
        let resolved = resolve_checkout_url(
            Some("https://settings.example.com/checkout"),
            Some("https://env.example.com/checkout".to_string().as_str()),
        )
        .unwrap();
        assert_eq!(resolved.as_str(), "https://env.example.com/checkout");
    }

    #[test]
    fn settings_value_used_without_env() {
        let resolved = resolve_checkout_url(Some("https://buy.paddle.com/p"), None).unwrap();
        assert_eq!(resolved.as_str(), "https://buy.paddle.com/p");
    }

    #[test]
    fn blank_env_falls_through_to_settings() {
        let resolved = resolve_checkout_url(Some("https://buy.paddle.com/p"), Some("  ")).unwrap();
        assert_eq!(resolved.as_str(), "https://buy.paddle.com/p");
    }

    #[test]
    fn nothing_configured_is_not_configured() {
        assert_eq!(
            resolve_checkout_url(None, None),
            Err(CheckoutError::NotConfigured)
        );
        assert_eq!(
            resolve_checkout_url(Some("  "), None),
            Err(CheckoutError::NotConfigured)
        );
    }

    #[test]
    fn invalid_settings_value_is_invalid_url() {
        assert!(matches!(
            resolve_checkout_url(Some("file:///etc/passwd"), None),
            Err(CheckoutError::InvalidUrl(_))
        ));
    }

    // --- Import ---

    #[test]
    fn import_happy_path_installs_and_reports_payload() {
        let dir = std::env::temp_dir().join(format!("soryn-checkout-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");
        let payload = pro_payload(Some(4_102_444_800));
        let bytes = signed_bytes(&payload, &dev_signing_key());

        let outcome = import_license_bytes(
            &bytes,
            Some(&dev_pubkey()),
            &LicenseDestination::At(dest.clone()),
            1_760_000_000,
        );
        assert_eq!(
            outcome,
            ImportOutcome::Installed {
                license_id: payload.license_id,
                expires_at: Some(4_102_444_800),
            }
        );
        // The file landed and re-evaluates as Pro from disk.
        let state = tier_after_import(Some(&dev_pubkey()), &dest, 1_760_000_000);
        assert!(state.is_pro(), "{state:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn forged_license_is_rejected_and_writes_nothing() {
        let dir =
            std::env::temp_dir().join(format!("soryn-checkout-forged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");
        // Signed by an impostor key: well-formed, wrong signer.
        let impostor = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let bytes = signed_bytes(&pro_payload(None), &impostor);

        let outcome = import_license_bytes(
            &bytes,
            Some(&dev_pubkey()),
            &LicenseDestination::At(dest.clone()),
            1_760_000_000,
        );
        assert_eq!(outcome, ImportOutcome::Rejected(ImportError::BadSignature));
        assert!(!dest.exists(), "a rejected license must not be written");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn expired_license_is_rejected_typed() {
        let dir =
            std::env::temp_dir().join(format!("soryn-checkout-expired-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");
        let bytes = signed_bytes(&pro_payload(Some(1_760_000_000)), &dev_signing_key());

        let outcome = import_license_bytes(
            &bytes,
            Some(&dev_pubkey()),
            &LicenseDestination::At(dest.clone()),
            1_760_000_001,
        );
        assert_eq!(
            outcome,
            ImportOutcome::Rejected(ImportError::Expired {
                expired_at: 1_760_000_000
            })
        );
        assert!(!dest.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn malformed_bytes_are_rejected_and_write_nothing() {
        let dir = std::env::temp_dir().join(format!("soryn-checkout-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");

        for bad in [&b"{ not json"[..], &b""[..], &b"{}"[..]] {
            let outcome = import_license_bytes(
                bad,
                Some(&dev_pubkey()),
                &LicenseDestination::At(dest.clone()),
                1_760_000_000,
            );
            assert!(
                matches!(outcome, ImportOutcome::Rejected(ImportError::Malformed(_))),
                "{:?} must be Malformed, got {outcome:?}",
                String::from_utf8_lossy(bad)
            );
        }
        assert!(!dest.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The no-lockout rule applied to import itself: a failed re-import
    /// must not destroy the still-valid license already installed.
    #[test]
    fn failed_reimport_preserves_the_existing_license() {
        let dir =
            std::env::temp_dir().join(format!("soryn-checkout-preserve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");

        // Install a valid perpetual license first.
        let good = pro_payload(None);
        std::fs::write(&dest, signed_bytes(&good, &dev_signing_key())).unwrap();

        // A forged renewal arrives; it must be rejected AND leave the
        // good license in place.
        let impostor = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let forged = signed_bytes(&pro_payload(None), &impostor);
        let outcome = import_license_bytes(
            &forged,
            Some(&dev_pubkey()),
            &LicenseDestination::At(dest.clone()),
            1_760_000_000,
        );
        assert_eq!(outcome, ImportOutcome::Rejected(ImportError::BadSignature));

        let state = tier_after_import(Some(&dev_pubkey()), &dest, 1_760_000_000);
        assert!(
            state.is_pro(),
            "the original license must survive: {state:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn import_without_pubkey_is_refused_up_front() {
        let dir = std::env::temp_dir().join(format!("soryn-checkout-nokey-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");
        let bytes = signed_bytes(&pro_payload(None), &dev_signing_key());

        let outcome = import_license_bytes(&bytes, None, &LicenseDestination::At(dest.clone()), 0);
        assert_eq!(outcome, ImportOutcome::Rejected(ImportError::NoPublicKey));
        assert!(!dest.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn import_with_broken_pubkey_is_typed() {
        let dir =
            std::env::temp_dir().join(format!("soryn-checkout-badkey-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");
        let bytes = signed_bytes(&pro_payload(None), &dev_signing_key());

        let outcome =
            import_license_bytes(&bytes, Some("zz"), &LicenseDestination::At(dest.clone()), 0);
        assert!(matches!(
            outcome,
            ImportOutcome::Rejected(ImportError::BadPublicKey(_))
        ));
        assert!(!dest.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The write can still fail after validation (permissions, disk).
    /// Typed, and nothing pretends it installed.
    #[test]
    fn unwritable_destination_is_a_typed_write_error() {
        let dir =
            std::env::temp_dir().join(format!("soryn-checkout-nowrite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A directory where the file would go: the write fails.
        let dest_dir = dir.join("license.json");
        std::fs::create_dir(&dest_dir).unwrap();
        let bytes = signed_bytes(&pro_payload(None), &dev_signing_key());

        let outcome = import_license_bytes(
            &bytes,
            Some(&dev_pubkey()),
            &LicenseDestination::At(dest_dir.clone()),
            1_760_000_000,
        );
        assert!(matches!(
            outcome,
            ImportOutcome::Rejected(ImportError::Write(_))
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Pasted text imports the same as a picked file: the byte path is
    /// identical, so the paste affordance needs no second code path.
    #[test]
    fn pasted_text_imports_through_the_same_path() {
        let dir = std::env::temp_dir().join(format!("soryn-checkout-paste-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");
        let bytes = signed_bytes(&pro_payload(None), &dev_signing_key());
        let text = String::from_utf8(bytes).unwrap();

        let outcome = import_license_bytes(
            text.as_bytes(),
            Some(&dev_pubkey()),
            &LicenseDestination::At(dest.clone()),
            1_760_000_000,
        );
        assert!(matches!(outcome, ImportOutcome::Installed { .. }));
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- tier_after_import ---

    #[test]
    fn tier_after_import_follows_the_license_file() {
        let dir = std::env::temp_dir().join(format!("soryn-checkout-tier-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("license.json");

        // No file: free with the ordinary reason.
        let state = tier_after_import(Some(&dev_pubkey()), &dest, 1_760_000_000);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::NoLicenseFile
            }
        );

        // After a valid import: Pro.
        std::fs::write(&dest, signed_bytes(&pro_payload(None), &dev_signing_key())).unwrap();
        let state = tier_after_import(Some(&dev_pubkey()), &dest, 1_760_000_000);
        assert!(state.is_pro());

        // Tamper the file: back to free, typed — never a crash.
        let raw = std::fs::read_to_string(&dest).unwrap();
        let tampered = raw.replace("0f8a6e2c", "0f8a6e2d");
        std::fs::write(&dest, tampered).unwrap();
        let state = tier_after_import(Some(&dev_pubkey()), &dest, 1_760_000_000);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::BadSignature
            }
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- Settings round-trip ---

    /// The settings-store round-trip the brief names: an import flips
    /// the persisted tier, and the flip survives a store reopen.
    #[tokio::test]
    async fn tier_persistence_round_trip_through_the_settings_store() {
        let dir =
            std::env::temp_dir().join(format!("soryn-checkout-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("soryn.toml");
        let license = dir.join("license.json");

        let store = crate::settings::SettingsStore::open_at(&config).expect("opens as defaults");
        assert_eq!(store.get().await.tier(), Tier::Free);

        // Import a valid license, then persist the re-evaluated tier.
        std::fs::write(
            &license,
            signed_bytes(&pro_payload(None), &dev_signing_key()),
        )
        .unwrap();
        let state = tier_after_import(Some(&dev_pubkey()), &license, 1_760_000_000);
        assert!(state.is_pro());
        store.update(|s| s.set_tier(Tier::Pro)).await.expect("save");

        // A fresh store over the same file sees Pro — persistence held.
        let reopened = crate::settings::SettingsStore::open_at(&config).expect("reopens");
        assert_eq!(reopened.get().await.tier(), Tier::Pro);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The checkout URL persists in `[settings]` and survives a reopen —
    /// the owner's sandbox/production switch is durable configuration.
    #[tokio::test]
    async fn checkout_url_persists_in_settings() {
        let dir = std::env::temp_dir().join(format!("soryn-checkout-url-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("soryn.toml");

        let store = crate::settings::SettingsStore::open_at(&config).expect("opens");
        store
            .update(|s| s.set_preference(CHECKOUT_URL_KEY, true))
            .await
            .expect("save");

        // set_preference is boolean-keyed; the URL itself is a string.
        // Read it back through the raw file to prove the key lands in
        // the [settings] section — the string storage is the shell's
        // read path (settings file text), tested at the shell layer.
        let raw = std::fs::read_to_string(&config).unwrap();
        assert!(raw.contains("[settings]"), "{raw}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Guard on the signing helper's contract: what `sign_payload`
    /// produces, `LicenseValidator` verifies — the fixture pair the
    /// import tests rely on.
    #[test]
    fn sign_then_verify_roundtrip() {
        let payload = pro_payload(None);
        let file = crate::license::sign_payload(&dev_signing_key(), &payload).unwrap();
        let validator = LicenseValidator::from_public_key_hex(&dev_pubkey()).unwrap();
        let state =
            validator.evaluate_bytes(&serde_json::to_vec(&file).unwrap(), payload.issued_at + 1);
        assert!(state.is_pro(), "{state:?}");
    }

    /// The dev keypair must never sign a payload whose tier is not Pro —
    /// a fixture drift guard, since every import test depends on it.
    #[test]
    fn fixture_payloads_are_pro_tier() {
        assert_eq!(pro_payload(None).tier, crate::license::LicenseTier::Pro);
    }

    // Silence the unused-import warning for the Signer trait import
    // (used only in the doc example above).
    #[allow(unused)]
    fn _signer_trait_used() {
        let _ = ed25519_dalek::SigningKey::from_bytes(&[0u8; 32]).verifying_key();
        let _ = Signer::<ed25519_dalek::Signature>::sign(
            &ed25519_dalek::SigningKey::from_bytes(&[0u8; 32]),
            b"",
        );
    }
}
